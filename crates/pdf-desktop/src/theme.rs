use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use eframe::egui;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThemePreference {
    System,
    Dark,
    Light,
}

impl ThemePreference {
    pub fn label(self) -> &'static str {
        match self {
            Self::System => "跟随系统",
            Self::Dark => "深色外观",
            Self::Light => "浅色外观",
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ThemeTokens {
    pub is_dark: bool,
    pub app_chrome: egui::Color32,
    pub surface_elevated: egui::Color32,
    pub canvas_backdrop: egui::Color32,
    pub hairline_border: egui::Color32,
    pub vector_accent: egui::Color32,
    pub accent_text: egui::Color32,
    pub scan_accent: egui::Color32,
    pub text_primary: egui::Color32,
    pub text_muted: egui::Color32,
}

impl ThemeTokens {
    pub fn dark() -> Self {
        Self {
            is_dark: true,
            app_chrome: egui::Color32::from_rgb(0x12, 0x14, 0x1A),
            surface_elevated: egui::Color32::from_rgb(0x1A, 0x1D, 0x26),
            canvas_backdrop: egui::Color32::from_rgb(0x0D, 0x0F, 0x14),
            hairline_border: egui::Color32::from_rgb(0x28, 0x2D, 0x3A),
            vector_accent: egui::Color32::from_rgb(0x25, 0x63, 0xEB),
            accent_text: egui::Color32::from_rgb(0x60, 0xA5, 0xFA),
            scan_accent: egui::Color32::from_rgb(0xF5, 0x9E, 0x0B),
            text_primary: egui::Color32::from_rgb(0xF1, 0xF5, 0xF9),
            text_muted: egui::Color32::from_rgb(0x94, 0xA3, 0xB8),
        }
    }

    pub fn light() -> Self {
        Self {
            is_dark: false,
            app_chrome: egui::Color32::from_rgb(0xF8, 0xFA, 0xFC),
            surface_elevated: egui::Color32::from_rgb(0xFF, 0xFF, 0xFF),
            canvas_backdrop: egui::Color32::from_rgb(0xE2, 0xE8, 0xF0),
            hairline_border: egui::Color32::from_rgb(0xCB, 0xD5, 0xE1),
            vector_accent: egui::Color32::from_rgb(0x1D, 0x4E, 0xD8),
            accent_text: egui::Color32::from_rgb(0x1D, 0x4E, 0xD8),
            scan_accent: egui::Color32::from_rgb(0xB4, 0x53, 0x09),
            text_primary: egui::Color32::from_rgb(0x0F, 0x17, 0x2A),
            text_muted: egui::Color32::from_rgb(0x64, 0x74, 0x8B),
        }
    }
}

fn find_system_ui_cjk_font() -> Option<Vec<u8>> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    #[cfg(target_os = "windows")]
    {
        let windir = std::env::var("WINDIR").unwrap_or_else(|_| r"C:\Windows".to_string());
        let fonts = PathBuf::from(windir).join("Fonts");
        for file in ["msyh.ttc", "Deng.ttf", "simhei.ttf", "simsun.ttc"] {
            candidates.push(fonts.join(file));
        }
    }
    #[cfg(target_os = "macos")]
    {
        for path in [
            "/System/Library/Fonts/PingFang.ttc",
            "/System/Library/Fonts/STHeiti Medium.ttc",
            "/System/Library/Fonts/Supplemental/Songti.ttc",
        ] {
            candidates.push(PathBuf::from(path));
        }
    }
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        for path in [
            "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
            "/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc",
        ] {
            candidates.push(PathBuf::from(path));
        }
    }

    for path in candidates {
        if let Ok(bytes) = fs::read(&path) {
            return Some(bytes);
        }
    }
    None
}

/// Loads native system CJK UI font (`Microsoft YaHei` on Windows, `PingFang SC` on macOS)
/// into `egui::FontDefinitions` so all UI chrome renders crisp Chinese + Latin text offline.
pub fn install_cjk_ui_fonts(ctx: &egui::Context) {
    let Some(bytes) = find_system_ui_cjk_font() else {
        return;
    };
    let mut defs = egui::FontDefinitions::default();
    defs.font_data.insert(
        "system_cjk_ui".to_owned(),
        Arc::new(egui::FontData::from_owned(bytes)),
    );
    if let Some(prop) = defs.families.get_mut(&egui::FontFamily::Proportional) {
        prop.insert(0, "system_cjk_ui".to_owned());
    }
    if let Some(mono) = defs.families.get_mut(&egui::FontFamily::Monospace) {
        mono.push("system_cjk_ui".to_owned());
    }
    ctx.set_fonts(defs);
}

/// Applies locked visual design tokens (colors, 8–10pt radii, 34pt controls, 14pt base font,
/// visible keyboard focus rings) to `ctx` according to `pref` and OS theme.
pub fn apply_modern_theme(ctx: &egui::Context, pref: ThemePreference) -> ThemeTokens {
    let is_dark = match pref {
        ThemePreference::Dark => true,
        ThemePreference::Light => false,
        ThemePreference::System => {
            let sys = ctx.input(|i| i.raw.system_theme);
            !matches!(sys, Some(egui::Theme::Light))
        }
    };

    let tokens = if is_dark {
        ThemeTokens::dark()
    } else {
        ThemeTokens::light()
    };

    ctx.all_styles_mut(|style| {
        let mut visuals = if is_dark {
            egui::Visuals::dark()
        } else {
            egui::Visuals::light()
        };

        visuals.panel_fill = tokens.app_chrome;
        visuals.window_fill = tokens.surface_elevated;
        visuals.extreme_bg_color = tokens.canvas_backdrop;
        visuals.faint_bg_color = tokens.surface_elevated;
        visuals.override_text_color = None;
        visuals.weak_text_color = Some(tokens.text_muted);
        visuals.warn_fg_color = tokens.scan_accent;

        let radius_ctrl = egui::CornerRadius::same(8);
        let radius_pop = egui::CornerRadius::same(10);
        visuals.window_corner_radius = radius_pop;
        visuals.menu_corner_radius = radius_pop;
        visuals.window_stroke = egui::Stroke::new(1.0, tokens.hairline_border);

        visuals.widgets.noninteractive.bg_fill = tokens.app_chrome;
        visuals.widgets.noninteractive.weak_bg_fill = tokens.app_chrome;
        visuals.widgets.noninteractive.bg_stroke = egui::Stroke::new(1.0, tokens.hairline_border);
        visuals.widgets.noninteractive.fg_stroke = egui::Stroke::new(1.0, tokens.text_primary);
        visuals.widgets.noninteractive.corner_radius = radius_ctrl;

        visuals.widgets.inactive.bg_fill = tokens.surface_elevated;
        visuals.widgets.inactive.weak_bg_fill = tokens.surface_elevated;
        visuals.widgets.inactive.bg_stroke = egui::Stroke::new(1.0, tokens.hairline_border);
        visuals.widgets.inactive.fg_stroke = egui::Stroke::new(1.2, tokens.text_primary);
        visuals.widgets.inactive.corner_radius = radius_ctrl;

        let hover_bg = if is_dark {
            egui::Color32::from_rgb(0x25, 0x2A, 0x37)
        } else {
            egui::Color32::from_rgb(0xF1, 0xF5, 0xF9)
        };
        visuals.widgets.hovered.bg_fill = hover_bg;
        visuals.widgets.hovered.weak_bg_fill = hover_bg;
        visuals.widgets.hovered.bg_stroke = egui::Stroke::new(1.2, tokens.vector_accent);
        visuals.widgets.hovered.fg_stroke = egui::Stroke::new(1.4, tokens.text_primary);
        visuals.widgets.hovered.corner_radius = radius_ctrl;

        let active_bg = if is_dark {
            egui::Color32::from_rgb(0x1E, 0x3A, 0x8A)
        } else {
            egui::Color32::from_rgb(0xDB, 0xEA, 0xFE)
        };
        visuals.widgets.active.bg_fill = active_bg;
        visuals.widgets.active.weak_bg_fill = active_bg;
        visuals.widgets.active.bg_stroke = egui::Stroke::new(1.5, tokens.vector_accent);
        // Critical: `Visuals::strong_text_color()` falls back to `widgets.active.fg_stroke.color`!
        // Keep `fg_stroke` set to `tokens.text_primary` so `.strong()` text is crisp dark slate in Light Mode!
        visuals.widgets.active.fg_stroke = egui::Stroke::new(1.5, tokens.text_primary);
        visuals.widgets.active.corner_radius = radius_ctrl;

        visuals.widgets.open.bg_fill = hover_bg;
        visuals.widgets.open.weak_bg_fill = hover_bg;
        visuals.widgets.open.bg_stroke = egui::Stroke::new(1.2, tokens.vector_accent);
        visuals.widgets.open.fg_stroke = egui::Stroke::new(1.4, tokens.text_primary);
        visuals.widgets.open.corner_radius = radius_ctrl;

        visuals.selection.bg_fill = if is_dark {
            egui::Color32::from_rgb(0x1D, 0x4E, 0xD8)
        } else {
            egui::Color32::from_rgb(0xDB, 0xEA, 0xFE)
        };
        visuals.selection.stroke = egui::Stroke::new(
            1.5,
            if is_dark {
                egui::Color32::WHITE
            } else {
                egui::Color32::from_rgb(0x1E, 0x40, 0xAF)
            },
        );

        style.visuals = visuals;
        style.animation_time = 0.10;
        style.spacing.interact_size = egui::vec2(34.0, 34.0);
        style.spacing.button_padding = egui::vec2(10.0, 6.0);
        style.spacing.item_spacing = egui::vec2(8.0, 8.0);
        style.spacing.window_margin = egui::Margin::same(12);

        let mut text_styles = BTreeMap::new();
        text_styles.insert(
            egui::TextStyle::Heading,
            egui::FontId::new(20.0, egui::FontFamily::Proportional),
        );
        text_styles.insert(
            egui::TextStyle::Body,
            egui::FontId::new(14.0, egui::FontFamily::Proportional),
        );
        text_styles.insert(
            egui::TextStyle::Button,
            egui::FontId::new(14.0, egui::FontFamily::Proportional),
        );
        text_styles.insert(
            egui::TextStyle::Small,
            egui::FontId::new(12.0, egui::FontFamily::Proportional),
        );
        text_styles.insert(
            egui::TextStyle::Monospace,
            egui::FontId::new(13.0, egui::FontFamily::Monospace),
        );
        style.text_styles = text_styles;
    });

    tokens
}
