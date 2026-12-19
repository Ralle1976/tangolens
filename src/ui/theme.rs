//! Color tokens, contrast guards, and egui visual configuration for Dark and Light themes.

use crate::types::{DiffStatus, ThemeMode};
use egui::{Color32, FontId, Margin, Rounding, Stroke, TextStyle, Visuals};

/// Crisp, high-contrast color palette and spacing contract for TangoLens.
///
/// Enforces Deep Obsidian (`#0F1115`) / Card (`#161920`) in Dark mode and
/// Clean Paper (`#F8FAFC`) in Light mode, with strictly one primary accent
/// (Cobalt Blue `#2563EB`) and semantic green/amber/red reserved for disk space
/// alerts and destructive delete actions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TangoTheme {
    pub mode: ThemeMode,
    pub bg_canvas: Color32,
    pub bg_panel: Color32,
    pub bg_elevated: Color32,
    pub bg_hover: Color32,
    pub bg_selected: Color32,
    pub border_subtle: Color32,
    pub border_strong: Color32,
    pub text_primary: Color32,
    pub text_secondary: Color32,
    pub text_muted: Color32,
    pub text_on_accent: Color32,
    pub accent: Color32,
    pub accent_soft: Color32,
    pub space_ok: Color32,
    pub space_warn: Color32,
    pub space_critical: Color32,
    pub danger_text: Color32,
    pub danger_bg: Color32,
    pub folder_tint: Color32,
    pub bookmark_star: Color32,
    pub diff_only_left_fg: Color32,
    pub diff_only_left_bg: Color32,
    pub diff_only_right_fg: Color32,
    pub diff_only_right_bg: Color32,
    pub diff_newer_fg: Color32,
    pub diff_newer_bg: Color32,
    pub diff_mismatch_fg: Color32,
    pub diff_mismatch_bg: Color32,
}

impl TangoTheme {
    /// Deep Obsidian canvas (`#0F1115`).
    pub const DARK_BG_CANVAS: Color32 = Color32::from_rgb(0x0F, 0x11, 0x15);
    /// Dark card surface (`#161920`).
    pub const DARK_BG_CARD: Color32 = Color32::from_rgb(0x16, 0x19, 0x20);
    /// Clean Paper canvas (`#F8FAFC`).
    pub const LIGHT_BG_CANVAS: Color32 = Color32::from_rgb(0xF8, 0xFA, 0xFC);
    /// Strictly single primary accent: Cobalt Blue (`#2563EB`).
    pub const ACCENT_COBALT: Color32 = Color32::from_rgb(0x25, 0x63, 0xEB);

    /// Construct the Deep Obsidian dark theme.
    pub const fn dark() -> Self {
        Self {
            mode: ThemeMode::Dark,
            bg_canvas: Self::DARK_BG_CANVAS,
            bg_panel: Self::DARK_BG_CARD,
            bg_elevated: Color32::from_rgb(0x1D, 0x21, 0x2B),
            bg_hover: Color32::from_rgb(0x23, 0x28, 0x34),
            bg_selected: Color32::from_rgb(0x18, 0x24, 0x3E),
            border_subtle: Color32::from_rgb(0x26, 0x2C, 0x38),
            border_strong: Color32::from_rgb(0x36, 0x3E, 0x4F),
            text_primary: Color32::from_rgb(0xF1, 0xF5, 0xF9),
            text_secondary: Color32::from_rgb(0x94, 0xA3, 0xB8),
            text_muted: Color32::from_rgb(0x8E, 0x9A, 0xAE),
            text_on_accent: Color32::WHITE,
            accent: Self::ACCENT_COBALT,
            accent_soft: Color32::from_rgba_premultiplied(0x25, 0x63, 0xEB, 0x2E),
            space_ok: Color32::from_rgb(0x10, 0xB9, 0x81),
            space_warn: Color32::from_rgb(0xF5, 0x9E, 0x0B),
            space_critical: Color32::from_rgb(0xEF, 0x44, 0x44),
            danger_text: Color32::from_rgb(0xFC, 0xA5, 0xA5),
            danger_bg: Color32::from_rgb(0x3B, 0x16, 0x1A),
            folder_tint: Color32::from_rgb(0x93, 0xC5, 0xFD),
            bookmark_star: Color32::from_rgb(0xFB, 0xBF, 0x24),
            diff_only_left_fg: Color32::from_rgb(0x93, 0xC5, 0xFD),
            diff_only_left_bg: Color32::from_rgb(0x17, 0x25, 0x54),
            diff_only_right_fg: Color32::from_rgb(0xE9, 0xD5, 0xFF),
            diff_only_right_bg: Color32::from_rgb(0x2E, 0x10, 0x65),
            diff_newer_fg: Color32::from_rgb(0x6E, 0xE7, 0xB7),
            diff_newer_bg: Color32::from_rgb(0x06, 0x3B, 0x2B),
            diff_mismatch_fg: Color32::from_rgb(0xFC, 0xD3, 0x4D),
            diff_mismatch_bg: Color32::from_rgb(0x42, 0x20, 0x06),
        }
    }

    /// Construct the Clean Paper light theme.
    pub const fn light() -> Self {
        Self {
            mode: ThemeMode::Light,
            bg_canvas: Self::LIGHT_BG_CANVAS,
            bg_panel: Color32::WHITE,
            bg_elevated: Color32::from_rgb(0xF1, 0xF5, 0xF9),
            bg_hover: Color32::from_rgb(0xE2, 0xE8, 0xF0),
            bg_selected: Color32::from_rgb(0xDB, 0xEA, 0xFE),
            border_subtle: Color32::from_rgb(0xE2, 0xE8, 0xF0),
            border_strong: Color32::from_rgb(0xCB, 0xD5, 0xE1),
            text_primary: Color32::from_rgb(0x0F, 0x17, 0x2A),
            text_secondary: Color32::from_rgb(0x47, 0x55, 0x69),
            text_muted: Color32::from_rgb(0x52, 0x60, 0x75),
            text_on_accent: Color32::WHITE,
            accent: Self::ACCENT_COBALT,
            accent_soft: Color32::from_rgba_premultiplied(0x25, 0x63, 0xEB, 0x1E),
            space_ok: Color32::from_rgb(0x05, 0x96, 0x69),
            space_warn: Color32::from_rgb(0xD9, 0x77, 0x06),
            space_critical: Color32::from_rgb(0xDC, 0x26, 0x26),
            danger_text: Color32::from_rgb(0xB9, 0x1C, 0x1C),
            danger_bg: Color32::from_rgb(0xFE, 0xE2, 0xE2),
            folder_tint: Color32::from_rgb(0x1E, 0x40, 0xAF),
            bookmark_star: Color32::from_rgb(0xB4, 0x53, 0x09),
            diff_only_left_fg: Color32::from_rgb(0x1E, 0x40, 0xAF),
            diff_only_left_bg: Color32::from_rgb(0xDB, 0xEA, 0xFE),
            diff_only_right_fg: Color32::from_rgb(0x6B, 0x21, 0xA8),
            diff_only_right_bg: Color32::from_rgb(0xF3, 0xE8, 0xFF),
            diff_newer_fg: Color32::from_rgb(0x06, 0x5F, 0x46),
            diff_newer_bg: Color32::from_rgb(0xD1, 0xFA, 0xE5),
            diff_mismatch_fg: Color32::from_rgb(0x92, 0x40, 0x0E),
            diff_mismatch_bg: Color32::from_rgb(0xFE, 0xF3, 0xC7),
        }
    }

    /// Resolve a [`TangoTheme`] for the given [`ThemeMode`].
    pub const fn for_mode(mode: ThemeMode) -> Self {
        match mode {
            ThemeMode::Dark => Self::dark(),
            ThemeMode::Light => Self::light(),
        }
    }

    /// Semantic disk-usage color reserved strictly for capacity warnings.
    pub fn usage_color(&self, used_ratio: f32) -> Color32 {
        if used_ratio >= 0.90 {
            self.space_critical
        } else if used_ratio >= 0.75 {
            self.space_warn
        } else {
            self.space_ok
        }
    }

    /// Return `(foreground, background)` badge colors for a [`DiffStatus`] row.
    pub const fn diff_badge_colors(&self, status: DiffStatus) -> (Color32, Color32) {
        match status {
            DiffStatus::OnlyLeft => (self.diff_only_left_fg, self.diff_only_left_bg),
            DiffStatus::OnlyRight => (self.diff_only_right_fg, self.diff_only_right_bg),
            DiffStatus::NewerLeft | DiffStatus::NewerRight => {
                (self.diff_newer_fg, self.diff_newer_bg)
            }
            DiffStatus::SizeMismatch => (self.diff_mismatch_fg, self.diff_mismatch_bg),
            DiffStatus::Identical => (self.text_muted, self.bg_elevated),
        }
    }

    /// Build `egui::Visuals` aligned with this theme's palette and crisp 1px hairlines.
    pub fn egui_visuals(&self) -> Visuals {
        let mut visuals = match self.mode {
            ThemeMode::Dark => Visuals::dark(),
            ThemeMode::Light => Visuals::light(),
        };

        let r_sm = Rounding::same(4.0);
        let r_md = Rounding::same(6.0);

        visuals.override_text_color = Some(self.text_primary);
        visuals.hyperlink_color = self.accent;
        visuals.warn_fg_color = self.space_warn;
        visuals.error_fg_color = self.space_critical;

        visuals.panel_fill = self.bg_canvas;
        visuals.window_fill = self.bg_panel;
        visuals.extreme_bg_color = self.bg_canvas;
        visuals.faint_bg_color = self.bg_elevated;
        visuals.code_bg_color = self.bg_elevated;

        visuals.window_rounding = r_md;
        visuals.window_stroke = Stroke::new(1.0_f32, self.border_subtle);
        visuals.menu_rounding = r_sm;

        visuals.selection.bg_fill = self.bg_selected;
        visuals.selection.stroke = Stroke::new(1.0_f32, self.accent);

        visuals.widgets.noninteractive.bg_fill = self.bg_panel;
        visuals.widgets.noninteractive.weak_bg_fill = self.bg_panel;
        visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, self.border_subtle);
        visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, self.text_secondary);
        visuals.widgets.noninteractive.rounding = r_sm;

        visuals.widgets.inactive.bg_fill = self.bg_elevated;
        visuals.widgets.inactive.weak_bg_fill = self.bg_elevated;
        visuals.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, self.border_subtle);
        visuals.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, self.text_primary);
        visuals.widgets.inactive.rounding = r_sm;

        visuals.widgets.hovered.bg_fill = self.bg_hover;
        visuals.widgets.hovered.weak_bg_fill = self.bg_hover;
        visuals.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, self.border_strong);
        visuals.widgets.hovered.fg_stroke = Stroke::new(1.0_f32, self.text_primary);
        visuals.widgets.hovered.rounding = r_sm;

        visuals.widgets.active.bg_fill = self.bg_selected;
        visuals.widgets.active.weak_bg_fill = self.bg_selected;
        visuals.widgets.active.bg_stroke = Stroke::new(1.0_f32, self.accent);
        visuals.widgets.active.fg_stroke = Stroke::new(1.0_f32, self.text_primary);
        visuals.widgets.active.rounding = r_sm;

        visuals.widgets.open.bg_fill = self.bg_elevated;
        visuals.widgets.open.weak_bg_fill = self.bg_elevated;
        visuals.widgets.open.bg_stroke = Stroke::new(1.0_f32, self.accent);
        visuals.widgets.open.fg_stroke = Stroke::new(1.0_f32, self.text_primary);
        visuals.widgets.open.rounding = r_sm;

        visuals.striped = false;
        visuals
    }

    /// Apply palette, typography scale, and crisp spacing onto the `egui::Context`.
    pub fn apply(&self, ctx: &egui::Context) {
        let mut style = (*ctx.style()).clone();
        style.visuals = self.egui_visuals();

        style.spacing.item_spacing = egui::vec2(8.0, 6.0);
        style.spacing.button_padding = egui::vec2(10.0, 5.0);
        style.spacing.window_margin = Margin::same(10.0);
        style.spacing.indent = 16.0;
        style.spacing.scroll.bar_width = 7.0;

        style
            .text_styles
            .insert(TextStyle::Heading, FontId::proportional(16.0));
        style
            .text_styles
            .insert(TextStyle::Body, FontId::proportional(13.0));
        style
            .text_styles
            .insert(TextStyle::Button, FontId::proportional(12.5));
        style
            .text_styles
            .insert(TextStyle::Small, FontId::proportional(11.5));
        style
            .text_styles
            .insert(TextStyle::Monospace, FontId::monospace(12.0));

        ctx.set_style(style);
    }
}

/// Apply the [`TangoTheme`] corresponding to `mode` onto the `egui::Context`.
pub fn apply_theme(ctx: &egui::Context, mode: ThemeMode) {
    TangoTheme::for_mode(mode).apply(ctx);
}

/// Compute WCAG 2.1 relative luminance for an opaque sRGB `Color32`.
pub fn relative_luminance(color: Color32) -> f32 {
    fn channel(c: u8) -> f32 {
        let srgb = f32::from(c) / 255.0;
        if srgb <= 0.03928 {
            srgb / 12.92
        } else {
            ((srgb + 0.055) / 1.055).powf(2.4)
        }
    }

    0.2126 * channel(color.r()) + 0.7152 * channel(color.g()) + 0.0722 * channel(color.b())
}

/// Compute the WCAG 2.1 contrast ratio (`1.0..=21.0`) between `fg` and `bg`.
pub fn contrast_ratio(fg: Color32, bg: Color32) -> f32 {
    let l1 = relative_luminance(fg);
    let l2 = relative_luminance(bg);
    let (bright, dark) = if l1 >= l2 { (l1, l2) } else { (l2, l1) };
    (bright + 0.05) / (dark + 0.05)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wcag_contrast_exceeds_aa_for_all_text_surfaces() {
        for mode in [ThemeMode::Dark, ThemeMode::Light] {
            let t = TangoTheme::for_mode(mode);
            for bg in [t.bg_canvas, t.bg_panel, t.bg_elevated, t.bg_selected] {
                assert!(
                    contrast_ratio(t.text_primary, bg) >= 4.5,
                    "{mode:?} primary text failed WCAG AA on {bg:?}"
                );
                assert!(
                    contrast_ratio(t.text_secondary, bg) >= 4.5,
                    "{mode:?} secondary text failed WCAG AA on {bg:?}"
                );
                assert!(
                    contrast_ratio(t.text_muted, bg) >= 4.5,
                    "{mode:?} muted text failed WCAG AA on {bg:?}"
                );
            }
            assert!(contrast_ratio(t.text_on_accent, t.accent) >= 4.5);
            assert!(contrast_ratio(t.danger_text, t.danger_bg) >= 4.5);
            assert!(contrast_ratio(t.danger_text, t.bg_panel) >= 4.5);
            assert!(contrast_ratio(t.bookmark_star, t.bg_panel) >= 4.5);
            assert!(contrast_ratio(t.bookmark_star, t.bg_canvas) >= 4.5);

            for status in [
                DiffStatus::OnlyLeft,
                DiffStatus::OnlyRight,
                DiffStatus::NewerLeft,
                DiffStatus::NewerRight,
                DiffStatus::SizeMismatch,
                DiffStatus::Identical,
            ] {
                let (fg, bg) = t.diff_badge_colors(status);
                assert!(
                    contrast_ratio(fg, bg) >= 4.5,
                    "{mode:?} diff badge {status:?} failed WCAG AA"
                );
            }
        }
    }

    #[test]
    fn apply_theme_smoke_test_headless() {
        let ctx = egui::Context::default();
        for mode in [ThemeMode::Dark, ThemeMode::Light] {
            let expected = TangoTheme::for_mode(mode);
            let _ = ctx.run(egui::RawInput::default(), |ctx| {
                apply_theme(ctx, mode);
            });
            assert_eq!(ctx.style().visuals.panel_fill, expected.bg_canvas);
            assert_eq!(ctx.style().visuals.window_fill, expected.bg_panel);
        }
    }

    #[test]
    fn usage_color_thresholds_follow_semantic_rules() {
        let t = TangoTheme::dark();
        assert_eq!(t.usage_color(0.42), t.space_ok);
        assert_eq!(t.usage_color(0.75), t.space_warn);
        assert_eq!(t.usage_color(0.90), t.space_critical);
    }
}
