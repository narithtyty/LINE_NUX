use egui::{
    epaint::Shadow, style::ScrollStyle, vec2, Color32, Context, CornerRadius, CursorIcon, FontId,
    Stroke, TextStyle, Visuals,
};
use serde::{Deserialize, Serialize};

/// Primary accent blue (`#2563EB`).
pub const ACCENT_BLUE: Color32 = Color32::from_rgb(0x25, 0x63, 0xEB);
/// Primary accent blue for Dark Mode (`#3B82F6`).
pub const ACCENT_BLUE_DARK: Color32 = Color32::from_rgb(0x3B, 0x82, 0xF6);

/// User-selectable color theme mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum ThemeMode {
    #[default]
    Light,
    Dark,
    System,
}

impl ThemeMode {
    pub const ALL: [Self; 3] = [Self::Light, Self::Dark, Self::System];

    pub fn label(self) -> &'static str {
        match self {
            Self::Light => "สว่าง",
            Self::Dark => "มืด",
            Self::System => "ตามระบบ",
        }
    }
}

/// Curated modern accent color presets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum AccentPreset {
    #[default]
    Blue,
    Emerald,
    Indigo,
    Rose,
    Amber,
}

impl AccentPreset {
    pub const ALL: [Self; 5] = [
        Self::Blue,
        Self::Emerald,
        Self::Indigo,
        Self::Rose,
        Self::Amber,
    ];

    pub fn primary(self) -> Color32 {
        match self {
            Self::Blue => Color32::from_rgb(0x25, 0x63, 0xEB),
            Self::Emerald => Color32::from_rgb(0x10, 0xB9, 0x81),
            Self::Indigo => Color32::from_rgb(0x4F, 0x46, 0xE5),
            Self::Rose => Color32::from_rgb(0xE1, 0x1D, 0x48),
            Self::Amber => Color32::from_rgb(0xD9, 0x77, 0x06),
        }
    }

    pub fn hover(self) -> Color32 {
        match self {
            Self::Blue => Color32::from_rgb(0x1D, 0x4E, 0xD8),
            Self::Emerald => Color32::from_rgb(0x05, 0x96, 0x69),
            Self::Indigo => Color32::from_rgb(0x43, 0x38, 0xCA),
            Self::Rose => Color32::from_rgb(0xBE, 0x12, 0x3C),
            Self::Amber => Color32::from_rgb(0xB4, 0x53, 0x09),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Blue => "น้ำเงิน",
            Self::Emerald => "เขียว",
            Self::Indigo => "คราม",
            Self::Rose => "แดงกุหลาบ",
            Self::Amber => "อำพัน",
        }
    }
}

/// Vertical spacing density for chat rows and timeline messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum ChatDensity {
    #[default]
    Comfortable,
    Compact,
}

impl ChatDensity {
    pub const ALL: [Self; 2] = [Self::Comfortable, Self::Compact];

    pub fn label(self) -> &'static str {
        match self {
            Self::Comfortable => "ปกติ",
            Self::Compact => "กะทัดรัด",
        }
    }
}

/// User-selectable typography scale for calm desktop readability.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum FontScale {
    Compact,
    #[default]
    Standard,
    Large,
}

impl FontScale {
    pub const ALL: [Self; 3] = [Self::Compact, Self::Standard, Self::Large];

    pub fn label(self) -> &'static str {
        match self {
            Self::Compact => "เล็ก",
            Self::Standard => "กลาง",
            Self::Large => "ใหญ่",
        }
    }

    pub fn body_size(self) -> f32 {
        match self {
            Self::Compact => 13.5,
            Self::Standard => 15.0,
            Self::Large => 16.5,
        }
    }

    pub fn small_size(self) -> f32 {
        match self {
            Self::Compact => 11.5,
            Self::Standard => 12.0,
            Self::Large => 13.5,
        }
    }

    pub fn heading_size(self) -> f32 {
        match self {
            Self::Compact => 18.0,
            Self::Standard => 19.5,
            Self::Large => 21.5,
        }
    }
}

/// Pure helper to evaluate dark mode preference from GNOME `color-scheme` and `gtk-theme` strings.
pub fn parse_system_dark_mode(color_scheme: Option<&str>, gtk_theme: Option<&str>) -> bool {
    if let Some(scheme) = color_scheme {
        let lower = scheme.trim().to_ascii_lowercase();
        if lower.contains("prefer-dark") {
            return true;
        }
        if lower.contains("prefer-light") {
            return false;
        }
    }
    gtk_theme.is_some_and(|theme| theme.trim().to_ascii_lowercase().contains("-dark"))
}

#[cfg(target_os = "linux")]
fn query_gnome_interface(key: &str) -> Option<String> {
    let output = std::process::Command::new("gsettings")
        .args(["get", "org.gnome.desktop.interface", key])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8(output.stdout).ok()?;
    crate::config::parse_gsettings_string(&stdout)
}

/// Detect whether the desktop currently prefers dark mode.
///
/// Linux uses GNOME `gsettings`; macOS reads the system `AppleInterfaceStyle` default.
pub fn detect_system_dark_mode() -> bool {
    #[cfg(target_os = "linux")]
    {
        let color_scheme = query_gnome_interface("color-scheme");
        let gtk_theme = if color_scheme
            .as_deref()
            .is_some_and(|s| s.to_ascii_lowercase().contains("prefer-dark"))
        {
            None
        } else {
            query_gnome_interface("gtk-theme")
        };
        parse_system_dark_mode(color_scheme.as_deref(), gtk_theme.as_deref())
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("defaults")
            .args(["read", "-g", "AppleInterfaceStyle"])
            .output()
            .ok()
            .filter(|out| out.status.success())
            .map(|out| {
                String::from_utf8_lossy(&out.stdout)
                    .trim()
                    .eq_ignore_ascii_case("Dark")
            })
            .unwrap_or(false)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        false
    }
}

/// Palette of semantic colors for the Modern Desktop Messenger workspace.
#[derive(Debug, Clone, Copy)]
pub struct LinePalette {
    pub accent: Color32,
    pub accent_hover: Color32,
    pub on_accent: Color32,
    pub rail_bg: Color32,
    pub sidebar_bg: Color32,
    pub chat_bg: Color32,
    pub surface_bg: Color32,
    pub surface_subtle: Color32,
    pub card_bg: Color32,
    pub outgoing_bubble: Color32,
    pub outgoing_text: Color32,
    pub incoming_bubble: Color32,
    pub incoming_text: Color32,
    pub primary_text: Color32,
    pub muted_text: Color32,
    pub composer_text: Color32,
    pub composer_placeholder: Color32,
    pub e2ee_badge: Color32,
    pub success: Color32,
    pub notification: Color32,
    pub unread_badge_bg: Color32,
    pub unread_badge_text: Color32,
    pub selected_chat_bg: Color32,
    pub hover_chat_bg: Color32,
    pub border: Color32,
    pub date_pill_bg: Color32,
    pub shadow: Color32,
    pub drop_overlay_bg: Color32,
    pub warning_bg: Color32,
    pub warning_text: Color32,
    pub error_bg: Color32,
    pub error_text: Color32,
    pub info_bg: Color32,
    pub info_text: Color32,
}

impl LinePalette {
    pub fn for_theme(dark_mode: bool) -> Self {
        Self::for_theme_with_accent(dark_mode, AccentPreset::Blue)
    }

    pub fn for_theme_with_accent(dark_mode: bool, accent: AccentPreset) -> Self {
        let primary = accent.primary();
        let hover = accent.hover();
        let [ar, ag, ab, _] = primary.to_array();

        if dark_mode {
            let accent_dark = if accent == AccentPreset::Blue {
                Color32::from_rgb(0x25, 0x63, 0xEB)
            } else {
                primary
            };
            Self {
                accent: accent_dark,
                accent_hover: hover,
                on_accent: Color32::WHITE,
                rail_bg: Color32::from_rgb(0x0B, 0x11, 0x20),
                sidebar_bg: Color32::from_rgb(0x11, 0x18, 0x27),
                chat_bg: Color32::from_rgb(0x0F, 0x17, 0x2A),
                surface_bg: Color32::from_rgb(0x1E, 0x29, 0x3B),
                surface_subtle: Color32::from_rgb(0x1E, 0x29, 0x3B),
                card_bg: Color32::from_rgb(0x1E, 0x29, 0x3B),
                outgoing_bubble: primary,
                outgoing_text: Color32::WHITE,
                incoming_bubble: Color32::from_rgb(0x33, 0x41, 0x55),
                incoming_text: Color32::from_rgb(0xF8, 0xFA, 0xFC),
                primary_text: Color32::from_rgb(0xF8, 0xFA, 0xFC),
                muted_text: Color32::from_rgb(0xCB, 0xD5, 0xE1),
                composer_text: Color32::from_rgb(0xCB, 0xD5, 0xE1),
                composer_placeholder: Color32::from_rgb(0x94, 0xA3, 0xB8),
                e2ee_badge: Color32::from_rgb(0x10, 0xB9, 0x81),
                success: Color32::from_rgb(0x10, 0xB9, 0x81),
                notification: Color32::from_rgb(0xEF, 0x44, 0x44),
                unread_badge_bg: Color32::from_rgb(0xEF, 0x44, 0x44),
                unread_badge_text: Color32::WHITE,
                selected_chat_bg: Color32::from_rgb(0x1E, 0x3A, 0x5F),
                hover_chat_bg: Color32::from_rgb(0x1E, 0x29, 0x3B),
                border: Color32::from_rgb(0x33, 0x41, 0x55),
                date_pill_bg: Color32::from_rgb(0x1E, 0x29, 0x3B),
                shadow: Color32::from_black_alpha(64),
                drop_overlay_bg: Color32::from_rgba_unmultiplied(ar, ag, ab, 36),
                warning_bg: Color32::from_rgb(0x42, 0x2C, 0x12),
                warning_text: Color32::from_rgb(0xFB, 0xBF, 0x24),
                error_bg: Color32::from_rgb(0x4B, 0x1D, 0x1D),
                error_text: Color32::from_rgb(0xFC, 0xA5, 0xA5),
                info_bg: Color32::from_rgb(0xE2, 0xE8, 0xF0),
                info_text: Color32::from_rgb(0x0F, 0x17, 0x2A),
            }
        } else {
            Self {
                accent: primary,
                accent_hover: hover,
                on_accent: Color32::WHITE,
                rail_bg: Color32::from_rgb(0xF5, 0xF7, 0xFA),
                sidebar_bg: Color32::from_rgb(0xF5, 0xF7, 0xFA),
                chat_bg: Color32::WHITE,
                surface_bg: Color32::WHITE,
                surface_subtle: Color32::from_rgb(0xF1, 0xF5, 0xF9),
                card_bg: Color32::WHITE,
                outgoing_bubble: primary,
                outgoing_text: Color32::WHITE,
                incoming_bubble: Color32::from_rgb(0xF1, 0xF5, 0xF9),
                incoming_text: Color32::from_rgb(0x1E, 0x29, 0x3B),
                primary_text: Color32::from_rgb(0x1E, 0x29, 0x3B),
                muted_text: Color32::from_rgb(0x64, 0x74, 0x8B),
                composer_text: Color32::from_rgb(0x47, 0x55, 0x69),
                composer_placeholder: Color32::from_rgb(0x94, 0xA3, 0xB8),
                e2ee_badge: Color32::from_rgb(0x10, 0xB9, 0x81),
                success: Color32::from_rgb(0x10, 0xB9, 0x81),
                notification: Color32::from_rgb(0xEF, 0x44, 0x44),
                unread_badge_bg: Color32::from_rgb(0xEF, 0x44, 0x44),
                unread_badge_text: Color32::WHITE,
                selected_chat_bg: Color32::from_rgb(0xE8, 0xF0, 0xFE),
                hover_chat_bg: Color32::from_rgb(0xF1, 0xF5, 0xF9),
                border: Color32::from_rgb(0xE2, 0xE8, 0xF0),
                date_pill_bg: Color32::from_rgb(0xF1, 0xF5, 0xF9),
                shadow: Color32::from_black_alpha(18),
                drop_overlay_bg: Color32::from_rgba_unmultiplied(ar, ag, ab, 24),
                warning_bg: Color32::from_rgb(0xFE, 0xF3, 0xC7),
                warning_text: Color32::from_rgb(0x92, 0x40, 0x0E),
                error_bg: Color32::from_rgb(0xFE, 0xE2, 0xE2),
                error_text: Color32::from_rgb(0x99, 0x1B, 0x1B),
                info_bg: Color32::from_rgb(0x0F, 0x17, 0x2A),
                info_text: Color32::from_rgb(0xF8, 0xFA, 0xFC),
            }
        }
    }
}

/// Apply the default blue accent light/dark theme and typography scale to `egui::Context`.
pub fn apply_theme(ctx: &Context, dark_mode: bool, font_scale: FontScale) {
    apply_theme_with_options(ctx, dark_mode, AccentPreset::Blue, font_scale, true);
}

/// Apply the Modern Desktop Messenger theme, accent preset, typography scale, floating thin
/// scrollbars, and animation preferences to `egui::Context`.
pub fn apply_theme_with_options(
    ctx: &Context,
    dark_mode: bool,
    accent: AccentPreset,
    font_scale: FontScale,
    animations_enabled: bool,
) {
    let palette = LinePalette::for_theme_with_accent(dark_mode, accent);
    let mut visuals = if dark_mode {
        Visuals::dark()
    } else {
        Visuals::light()
    };

    visuals.window_corner_radius = CornerRadius::same(12);
    visuals.menu_corner_radius = CornerRadius::same(10);
    visuals.panel_fill = palette.sidebar_bg;
    visuals.window_fill = palette.card_bg;
    visuals.window_stroke = Stroke::new(1.0_f32, palette.border);
    visuals.window_shadow = Shadow {
        offset: [0, 6],
        blur: 18,
        spread: 0,
        color: palette.shadow,
    };
    visuals.popup_shadow = Shadow {
        offset: [0, 4],
        blur: 12,
        spread: 0,
        color: palette.shadow,
    };
    visuals.extreme_bg_color = palette.surface_subtle;
    visuals.override_text_color = Some(palette.primary_text);

    visuals.selection.bg_fill = palette.accent;
    visuals.selection.stroke = Stroke::new(1.5_f32, palette.accent);
    visuals.hyperlink_color = palette.accent;
    visuals.interact_cursor = Some(CursorIcon::PointingHand);

    visuals.widgets.noninteractive.bg_fill = palette.surface_bg;
    visuals.widgets.noninteractive.weak_bg_fill = palette.surface_bg;
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, palette.border);
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, palette.primary_text);
    visuals.widgets.noninteractive.corner_radius = CornerRadius::same(10);

    visuals.widgets.inactive.bg_fill = palette.surface_subtle;
    visuals.widgets.inactive.weak_bg_fill = palette.surface_subtle;
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, palette.border);
    visuals.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, palette.primary_text);
    visuals.widgets.inactive.corner_radius = CornerRadius::same(10);

    visuals.widgets.hovered.bg_fill = palette.hover_chat_bg;
    visuals.widgets.hovered.weak_bg_fill = palette.hover_chat_bg;
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, palette.accent);
    visuals.widgets.hovered.fg_stroke = Stroke::new(1.0_f32, palette.primary_text);
    visuals.widgets.hovered.corner_radius = CornerRadius::same(10);

    visuals.widgets.active.bg_fill = palette.accent;
    visuals.widgets.active.weak_bg_fill = palette.accent;
    visuals.widgets.active.bg_stroke = Stroke::new(1.0_f32, palette.accent_hover);
    visuals.widgets.active.fg_stroke = Stroke::new(1.0_f32, palette.on_accent);
    visuals.widgets.active.corner_radius = CornerRadius::same(10);

    visuals.widgets.open.bg_fill = palette.surface_subtle;
    visuals.widgets.open.weak_bg_fill = palette.surface_subtle;
    visuals.widgets.open.bg_stroke = Stroke::new(1.0_f32, palette.accent);
    visuals.widgets.open.fg_stroke = Stroke::new(1.0_f32, palette.primary_text);
    visuals.widgets.open.corner_radius = CornerRadius::same(10);

    ctx.set_visuals(visuals);
    ctx.style_mut(|style| {
        style.spacing.item_spacing = vec2(8.0, 6.0);
        style.spacing.button_padding = vec2(10.0, 6.0);

        let mut scroll = ScrollStyle::floating();
        scroll.bar_width = 6.0;
        scroll.floating_width = 4.0;
        scroll.bar_inner_margin = 2.0;
        scroll.bar_outer_margin = 2.0;
        style.spacing.scroll = scroll;

        style.animation_time = if animations_enabled { 0.18 } else { 0.0 };

        style
            .text_styles
            .insert(TextStyle::Body, FontId::proportional(font_scale.body_size()));
        style.text_styles.insert(
            TextStyle::Button,
            FontId::proportional((font_scale.body_size() - 0.5).max(11.0)),
        );
        style.text_styles.insert(
            TextStyle::Small,
            FontId::proportional(font_scale.small_size()),
        );
        style.text_styles.insert(
            TextStyle::Monospace,
            FontId::monospace((font_scale.body_size() - 0.5).max(11.0)),
        );
        style.text_styles.insert(
            TextStyle::Heading,
            FontId::proportional(font_scale.heading_size()),
        );
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_system_dark_mode_handles_scheme_and_gtk_fallback() {
        assert!(parse_system_dark_mode(Some("prefer-dark"), None));
        assert!(parse_system_dark_mode(Some("PREFER-DARK"), Some("Yaru")));
        assert!(!parse_system_dark_mode(
            Some("prefer-light"),
            Some("Yaru-dark")
        ));
        assert!(parse_system_dark_mode(Some("default"), Some("Yaru-dark")));
        assert!(!parse_system_dark_mode(Some("default"), Some("Yaru")));
        assert!(parse_system_dark_mode(None, Some("Adwaita-dark")));
        assert!(!parse_system_dark_mode(None, None));
    }

    #[test]
    fn palette_uses_design_system_tokens_for_light_and_dark() {
        let light = LinePalette::for_theme_with_accent(false, AccentPreset::Blue);
        assert_eq!(light.rail_bg, Color32::from_rgb(0xF5, 0xF7, 0xFA));
        assert_eq!(light.chat_bg, Color32::WHITE);
        assert_eq!(light.accent, Color32::from_rgb(0x25, 0x63, 0xEB));
        assert_eq!(light.success, Color32::from_rgb(0x10, 0xB9, 0x81));
        assert_eq!(light.notification, Color32::from_rgb(0xEF, 0x44, 0x44));
        assert_eq!(light.selected_chat_bg, Color32::from_rgb(0xE8, 0xF0, 0xFE));
        assert_eq!(light.composer_text, Color32::from_rgb(0x47, 0x55, 0x69));
        assert_eq!(
            light.composer_placeholder,
            Color32::from_rgb(0x94, 0xA3, 0xB8)
        );
        assert_ne!(light.composer_text, light.primary_text);
        assert_ne!(light.composer_text, light.composer_placeholder);

        let dark = LinePalette::for_theme_with_accent(true, AccentPreset::Emerald);
        assert_eq!(dark.rail_bg, Color32::from_rgb(0x0B, 0x11, 0x20));
        assert_eq!(dark.sidebar_bg, Color32::from_rgb(0x11, 0x18, 0x27));
        assert_eq!(dark.chat_bg, Color32::from_rgb(0x0F, 0x17, 0x2A));
        assert_eq!(dark.accent, AccentPreset::Emerald.primary());
        assert_eq!(dark.outgoing_bubble, AccentPreset::Emerald.primary());
        assert_eq!(dark.selected_chat_bg, Color32::from_rgb(0x1E, 0x3A, 0x5F));
        assert_eq!(dark.composer_text, Color32::from_rgb(0xCB, 0xD5, 0xE1));
        assert_eq!(
            dark.composer_placeholder,
            Color32::from_rgb(0x94, 0xA3, 0xB8)
        );
        assert_ne!(dark.composer_text, dark.primary_text);
        assert_ne!(dark.composer_text, dark.composer_placeholder);
    }
}
