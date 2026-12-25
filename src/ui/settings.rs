use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver};

use anyhow::{Context, Result};
use egui::{
    vec2, Align, Align2, Area, Button, Color32, CornerRadius, CursorIcon, Frame, Id, Label, Layout,
    Margin, Order, Rect, RichText, ScrollArea, Sense, Slider, Stroke, Ui,
};
use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::config::AppPaths;
use crate::domain::{
    DesktopNotificationConfig, NotificationSoundConfig, NotificationSoundPreset, UiCommand,
};
use crate::ui::icons::{self, IconKind};
use crate::ui::theme::{AccentPreset, ChatDensity, FontScale, LinePalette, ThemeMode};
use crate::ui::ToastKind;

const SETTINGS_FILE_NAME: &str = "ui_settings.json";
static SETTINGS_TMP_SEQ: AtomicU64 = AtomicU64::new(0);
pub const MIN_SIDEBAR_WIDTH: f32 = 260.0;
pub const MAX_SIDEBAR_WIDTH: f32 = 450.0;
pub const DEFAULT_SIDEBAR_WIDTH: f32 = 320.0;

/// Sections available in the centered 2-column Settings modal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SettingsTab {
    #[default]
    General,
    Appearance,
    Chats,
    Notifications,
    Shortcuts,
    Privacy,
    Storage,
    About,
}

impl SettingsTab {
    pub const ALL: [Self; 8] = [
        Self::General,
        Self::Appearance,
        Self::Chats,
        Self::Notifications,
        Self::Shortcuts,
        Self::Privacy,
        Self::Storage,
        Self::About,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::General => "ทั่วไป",
            Self::Appearance => "หน้าตาและธีม",
            Self::Chats => "แชท",
            Self::Notifications => "การแจ้งเตือน",
            Self::Shortcuts => "คีย์ลัด",
            Self::Privacy => "ความเป็นส่วนตัว",
            Self::Storage => "พื้นที่จัดเก็บ",
            Self::About => "เกี่ยวกับ",
        }
    }

    pub fn icon(self) -> IconKind {
        match self {
            Self::General => IconKind::Sliders,
            Self::Appearance => IconKind::Sun,
            Self::Chats => IconKind::Chat,
            Self::Notifications => IconKind::Bell,
            Self::Shortcuts => IconKind::Keyboard,
            Self::Privacy => IconKind::Shield,
            Self::Storage => IconKind::HardDrive,
            Self::About => IconKind::Info,
        }
    }
}

/// Persistent desktop UI preferences saved to `<config_dir>/ui_settings.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct UiSettings {
    pub theme_mode: ThemeMode,
    pub accent_preset: AccentPreset,
    pub font_scale: FontScale,
    pub chat_density: ChatDensity,
    pub compact_mode: bool,
    pub sidebar_width: f32,
    pub nav_rail_collapsed: bool,
    pub animations_enabled: bool,
    pub hide_empty_chats: bool,
    pub in_app_toasts: bool,
    pub notification_sound_enabled: bool,
    pub notification_sound_preset: NotificationSoundPreset,
    pub notification_sound_volume: f32,
    pub mute_active_chat_sound: bool,
    pub desktop_notifications_enabled: bool,
    pub hide_notification_preview: bool,
    pub close_to_tray: bool,
    pub minimize_to_tray: bool,
    pub tray_badge: bool,
    pub global_shortcut: bool,
    // The actual XDG entry is authoritative, including changes outside this app.
    #[serde(skip)]
    pub autostart: bool,
}

impl Default for UiSettings {
    fn default() -> Self {
        Self {
            theme_mode: ThemeMode::Light,
            accent_preset: AccentPreset::Blue,
            font_scale: FontScale::Standard,
            chat_density: ChatDensity::Comfortable,
            compact_mode: false,
            sidebar_width: DEFAULT_SIDEBAR_WIDTH,
            nav_rail_collapsed: false,
            animations_enabled: true,
            hide_empty_chats: true,
            in_app_toasts: true,
            notification_sound_enabled: true,
            notification_sound_preset: NotificationSoundPreset::LineChime,
            notification_sound_volume: 0.8,
            mute_active_chat_sound: false,
            desktop_notifications_enabled: true,
            hide_notification_preview: false,
            close_to_tray: false,
            minimize_to_tray: false,
            tray_badge: true,
            global_shortcut: false,
            autostart: false,
        }
    }
}

impl UiSettings {
    /// Resolve whether dark mode is currently active given the OS desktop dark preference.
    pub fn effective_dark_mode(&self, system_dark: bool) -> bool {
        match self.theme_mode {
            ThemeMode::Light => false,
            ThemeMode::Dark => true,
            ThemeMode::System => system_dark,
        }
    }

    /// Clamp numeric fields to safe desktop layout bounds.
    pub fn sanitized(mut self) -> Self {
        if !self.sidebar_width.is_finite() {
            self.sidebar_width = DEFAULT_SIDEBAR_WIDTH;
        } else {
            self.sidebar_width = self
                .sidebar_width
                .clamp(MIN_SIDEBAR_WIDTH, MAX_SIDEBAR_WIDTH);
        }
        if !self.notification_sound_volume.is_finite() {
            self.notification_sound_volume = 0.8;
        } else {
            self.notification_sound_volume = self.notification_sound_volume.clamp(0.0, 1.0);
        }
        self
    }

    /// Build the runtime notification sound configuration for the backend worker.
    pub fn notification_sound_config(&self) -> NotificationSoundConfig {
        NotificationSoundConfig {
            enabled: self.notification_sound_enabled,
            preset: self.notification_sound_preset,
            volume: if self.notification_sound_volume.is_finite() {
                self.notification_sound_volume.clamp(0.0, 1.0)
            } else {
                0.8
            },
            mute_active_chat: self.mute_active_chat_sound,
        }
    }

    /// Build the runtime Linux OS desktop notification configuration for the backend worker.
    pub fn desktop_notification_config(&self) -> DesktopNotificationConfig {
        DesktopNotificationConfig {
            enabled: self.desktop_notifications_enabled,
            hide_preview: self.hide_notification_preview,
            mute_active_chat: self.mute_active_chat_sound,
        }
    }

    /// Load settings from `<config_dir>/ui_settings.json`, falling back to defaults on missing
    /// or malformed files.
    pub fn load(config_dir: &Path) -> Self {
        let path = config_dir.join(SETTINGS_FILE_NAME);
        let Ok(content) = std::fs::read_to_string(&path) else {
            return Self::default();
        };
        match serde_json::from_str::<Self>(&content) {
            Ok(parsed) => parsed.sanitized(),
            Err(err) => {
                warn!(path = %path.display(), error = %err, "Failed to parse ui_settings.json; using defaults");
                Self::default()
            }
        }
    }

    /// Atomically persist settings to `<config_dir>/ui_settings.json` via a temporary file rename.
    pub fn save(&self, config_dir: &Path) -> Result<()> {
        std::fs::create_dir_all(config_dir).with_context(|| {
            format!(
                "failed to ensure config directory {}",
                config_dir.display()
            )
        })?;
        let sanitized = self.clone().sanitized();
        let json = serde_json::to_string_pretty(&sanitized)
            .context("failed to serialize UiSettings")?;
        let target = config_dir.join(SETTINGS_FILE_NAME);
        let seq = SETTINGS_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = config_dir.join(format!(
            "{SETTINGS_FILE_NAME}.{}.{seq}.tmp",
            std::process::id()
        ));
        std::fs::write(&tmp, json)
            .with_context(|| format!("failed to write temporary settings {}", tmp.display()))?;
        if let Err(err) = std::fs::rename(&tmp, &target) {
            let _ = std::fs::remove_file(&tmp);
            return Err(err).with_context(|| {
                format!(
                    "failed to replace settings file {} from {}",
                    target.display(),
                    tmp.display()
                )
            });
        }
        Ok(())
    }
}

/// Ephemeral UI state for the Settings modal overlay.
#[derive(Debug, Default)]
pub struct SettingsModalState {
    pub open: bool,
    pub active_tab: SettingsTab,
    pub confirm_logout: bool,
    pub confirm_clear_cache: bool,
    pub cached_storage_bytes: Option<StorageStats>,
    pub storage_stats_rx: Option<Receiver<StorageStats>>,
    pub desktop: crate::desktop::Status,
}

impl SettingsModalState {
    pub fn open_default(&mut self) {
        self.open = true;
        self.confirm_logout = false;
        self.confirm_clear_cache = false;
    }

    pub fn close(&mut self) {
        self.open = false;
        self.confirm_logout = false;
        self.confirm_clear_cache = false;
    }

    fn start_storage_scan(&mut self, paths: &AppPaths, ctx: &egui::Context) {
        let paths_owned = paths.clone();
        let repaint_ctx = ctx.clone();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let stats = compute_storage_stats(&paths_owned);
            let _ = tx.send(stats);
            repaint_ctx.request_repaint();
        });
        self.storage_stats_rx = Some(rx);
    }

    fn poll_storage_scan(&mut self, ctx: &egui::Context) {
        let Some(rx) = self.storage_stats_rx.as_ref() else {
            return;
        };
        match rx.try_recv() {
            Ok(stats) => {
                self.cached_storage_bytes = Some(stats);
                self.storage_stats_rx = None;
            }
            Err(mpsc::TryRecvError::Empty) => {
                ctx.request_repaint_after(std::time::Duration::from_millis(80));
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                self.storage_stats_rx = None;
            }
        }
    }
}

/// On-disk byte sizes for local database and media cache directories.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StorageStats {
    pub db_bytes: u64,
    pub avatars_bytes: u64,
    pub images_bytes: u64,
    pub stickers_bytes: u64,
    pub files_bytes: u64,
}

impl StorageStats {
    pub fn total_cache_bytes(self) -> u64 {
        self.avatars_bytes
            .saturating_add(self.images_bytes)
            .saturating_add(self.stickers_bytes)
            .saturating_add(self.files_bytes)
    }

    pub fn total_bytes(self) -> u64 {
        self.db_bytes.saturating_add(self.total_cache_bytes())
    }
}

fn dir_size_bytes(dir: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut total: u64 = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        if let Ok(meta) = entry.metadata() {
            if meta.is_file() {
                total = total.saturating_add(meta.len());
            } else if meta.is_dir() {
                total = total.saturating_add(dir_size_bytes(&path));
            }
        }
    }
    total
}

/// Inspect local disk usage for SQLite database (including `-wal` and `-shm`) and media cache folders.
pub fn compute_storage_stats(paths: &AppPaths) -> StorageStats {
    let mut db_bytes = std::fs::metadata(&paths.db_path)
        .map(|m| m.len())
        .unwrap_or(0);
    for suffix in ["-wal", "-shm"] {
        let mut sidecar = paths.db_path.as_os_str().to_os_string();
        sidecar.push(suffix);
        if let Ok(meta) = std::fs::metadata(Path::new(&sidecar)) {
            db_bytes = db_bytes.saturating_add(meta.len());
        }
    }
    StorageStats {
        db_bytes,
        avatars_bytes: dir_size_bytes(&paths.avatars_dir),
        images_bytes: dir_size_bytes(&paths.images_dir),
        stickers_bytes: dir_size_bytes(&paths.stickers_dir),
        files_bytes: dir_size_bytes(&paths.files_dir),
    }
}

fn clear_dir_contents(dir: &Path) -> Result<u64> {
    if !dir.is_dir() {
        return Ok(0);
    }
    let mut freed: u64 = 0;
    for entry in std::fs::read_dir(dir)
        .with_context(|| format!("failed to read cache dir {}", dir.display()))?
    {
        let entry = entry?;
        let path = entry.path();
        let meta = entry.metadata()?;
        if meta.is_file() {
            let len = meta.len();
            std::fs::remove_file(&path)
                .with_context(|| format!("failed to remove cached file {}", path.display()))?;
            freed = freed.saturating_add(len);
        } else if meta.is_dir() {
            let sub = dir_size_bytes(&path);
            std::fs::remove_dir_all(&path)
                .with_context(|| format!("failed to remove cached subdir {}", path.display()))?;
            freed = freed.saturating_add(sub);
        }
    }
    Ok(freed)
}

/// Safely clear cached media files inside avatars, images, stickers, and files directories
/// without removing the directories themselves or touching `line_nux.db` or `session.json`.
pub fn clear_media_cache(paths: &AppPaths) -> Result<u64> {
    let mut freed: u64 = 0;
    for dir in [
        &paths.avatars_dir,
        &paths.images_dir,
        &paths.stickers_dir,
        &paths.files_dir,
    ] {
        freed = freed.saturating_add(clear_dir_contents(dir)?);
    }
    Ok(freed)
}

/// Format byte sizes into a concise human-readable string (B, KB, MB, GB).
pub fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

/// Compute the Settings modal dimensions constrained to the available screen size.
pub(crate) fn compute_settings_modal_size(screen_size: egui::Vec2) -> egui::Vec2 {
    let max_w = (screen_size.x - 32.0).max(260.0);
    let max_h = (screen_size.y - 32.0).max(240.0);
    let w = 680.0_f32.min(max_w);
    let h = 500.0_f32.min(max_h);
    egui::vec2(w, h)
}

/// Render the centered 2-column Settings modal.
///
/// Returns `true` if any [`UiSettings`] field was modified during this frame.
#[allow(clippy::too_many_arguments)]
pub fn render_settings_modal(
    ctx: &egui::Context,
    modal: &mut SettingsModalState,
    privacy: &mut super::privacy::Privacy,
    settings: &mut UiSettings,
    system_dark_mode: bool,
    display_name: &str,
    my_mid: &str,
    my_avatar_path: Option<&Path>,
    is_mock: bool,
    thai_font_name: Option<&str>,
    paths: &AppPaths,
    palette: &LinePalette,
    on_cmd: &mut dyn FnMut(UiCommand),
    _on_toast: &mut dyn FnMut(String, ToastKind),
) -> bool {
    if !modal.open {
        return false;
    }

    let snapshot = settings.clone();
    let screen = ctx.screen_rect();
    let mut close_requested = false;

    // 1. Dim backdrop (clicking outside closes modal)
    Area::new(Id::new("settings_modal_backdrop"))
        .fixed_pos(screen.min)
        .order(Order::Middle)
        .show(ctx, |ui| {
            let (rect, resp) = ui.allocate_exact_size(screen.size(), Sense::click());
            ui.painter()
                .rect_filled(rect, CornerRadius::ZERO, Color32::from_black_alpha(115));
            if resp.clicked() {
                close_requested = true;
            }
        });

    let modal_size = compute_settings_modal_size(screen.size());
    let modal_w = modal_size.x;
    let modal_h = modal_size.y;
    let nav_w = (modal_w * 0.27).clamp(140.0, 190.0);
    let content_w = (modal_w - nav_w - 1.0).max(180.0);
    let inner_w = (content_w - 36.0).max(140.0);
    let body_h = (modal_h - 82.0).max(100.0);

    // 2. Centered 2-column Settings card
    egui::Window::new("settings_modal_card")
        .id(Id::new("settings_modal_card"))
        .title_bar(false)
        .collapsible(false)
        .resizable(false)
        .order(Order::Foreground)
        .anchor(Align2::CENTER_CENTER, vec2(0.0, 0.0))
        .fixed_size(vec2(modal_w, modal_h))
        .constrain_to(screen)
        .frame(
            Frame::new()
                .fill(palette.card_bg)
                .stroke(Stroke::new(1.0_f32, palette.border))
                .corner_radius(CornerRadius::same(14))
                .shadow(egui::epaint::Shadow {
                    offset: [0, 12],
                    blur: 28,
                    spread: 0,
                    color: palette.shadow,
                })
                .inner_margin(Margin::ZERO),
        )
        .show(ctx, |ui| {
            ui.set_min_size(vec2(modal_w, modal_h));
            ui.set_max_size(vec2(modal_w, modal_h));

            let default_spacing_x = ui.spacing().item_spacing.x;
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = 0.0;

                // Left navigation column
                ui.allocate_ui_with_layout(
                    vec2(nav_w, modal_h),
                    Layout::top_down(Align::Min),
                    |ui| {
                        ui.spacing_mut().item_spacing.x = default_spacing_x;
                        ui.set_min_size(vec2(nav_w, modal_h));
                        ui.set_max_size(vec2(nav_w, modal_h));

                        Frame::new()
                            .fill(palette.sidebar_bg)
                            .corner_radius(CornerRadius {
                                nw: 14,
                                sw: 14,
                                ne: 0,
                                se: 0,
                            })
                            .inner_margin(Margin::symmetric(10, 14))
                            .show(ui, |ui| {
                                let nav_inner_w = (nav_w - 20.0).max(100.0);
                                let nav_inner_h = (modal_h - 28.0).max(100.0);
                                ui.set_min_size(vec2(nav_inner_w, nav_inner_h));
                                ui.set_max_size(vec2(nav_inner_w, nav_inner_h));

                                ui.horizontal(|ui| {
                                    ui.add_space(6.0);
                                    ui.label(
                                        RichText::new("ตั้งค่า")
                                            .heading()
                                            .strong()
                                            .color(palette.primary_text),
                                    );
                                });
                                ui.add_space(10.0);

                                ScrollArea::vertical()
                                    .id_salt("settings_nav_scroll")
                                    .max_height((modal_h - 68.0).max(100.0))
                                    .max_width(nav_inner_w)
                                    .auto_shrink([false, false])
                                    .show(ui, |ui| {
                                        ui.set_width(nav_inner_w);
                                        ui.set_max_width(nav_inner_w);
                                        for tab in SettingsTab::ALL {
                                            let active = modal.active_tab == tab;
                                            if render_nav_tab_row(ui, tab, active, palette) {
                                                modal.active_tab = tab;
                                                modal.confirm_logout = false;
                                                modal.confirm_clear_cache = false;
                                                if tab == SettingsTab::Storage
                                                    && modal.cached_storage_bytes.is_none()
                                                    && modal.storage_stats_rx.is_none()
                                                {
                                                    modal.start_storage_scan(paths, ui.ctx());
                                                }
                                            }
                                            ui.add_space(2.0);
                                        }
                                    });
                            });
                    },
                );

                // Vertical divider
                let (div_rect, _) = ui.allocate_exact_size(vec2(1.0, modal_h), Sense::hover());
                ui.painter()
                    .rect_filled(div_rect, CornerRadius::ZERO, palette.border);

                // Right content column
                ui.allocate_ui_with_layout(
                    vec2(content_w, modal_h),
                    Layout::top_down(Align::Min),
                    |ui| {
                        ui.spacing_mut().item_spacing.x = default_spacing_x;
                        ui.set_min_size(vec2(content_w, modal_h));
                        ui.set_max_size(vec2(content_w, modal_h));

                        Frame::new()
                            .fill(palette.card_bg)
                            .corner_radius(CornerRadius {
                                nw: 0,
                                sw: 0,
                                ne: 14,
                                se: 14,
                            })
                            .inner_margin(Margin::symmetric(18, 14))
                            .show(ui, |ui| {
                                let content_inner_h = (modal_h - 28.0).max(100.0);
                                ui.set_min_size(vec2(inner_w, content_inner_h));
                                ui.set_max_size(vec2(inner_w, content_inner_h));

                                // Header row
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new(modal.active_tab.label())
                                            .heading()
                                            .strong()
                                            .color(palette.primary_text),
                                    );
                                    ui.with_layout(
                                        Layout::right_to_left(Align::Center),
                                        |ui| {
                                            if icons::icon_button(
                                                ui,
                                                IconKind::Close,
                                                30.0,
                                                15.0,
                                                "ปิด (Esc)",
                                                false,
                                                palette,
                                            )
                                            .clicked()
                                            {
                                                close_requested = true;
                                            }
                                        },
                                    );
                                });

                                ui.add_space(6.0);
                                ui.separator();
                                ui.add_space(8.0);

                                ScrollArea::vertical()
                                    .id_salt(("settings_body_scroll", modal.active_tab as usize))
                                    .max_height(body_h)
                                    .max_width(inner_w)
                                    .auto_shrink([false, false])
                                    .show(ui, |ui| {
                                        ui.set_width(inner_w);
                                        ui.set_max_width(inner_w);
                                        match modal.active_tab {
                                            SettingsTab::General => render_general_tab(
                                                ui,
                                                modal,
                                                settings,
                                                display_name,
                                                my_mid,
                                                my_avatar_path,
                                                is_mock,
                                                palette,
                                                on_cmd,
                                                &mut close_requested,
                                            ),
                                            SettingsTab::Appearance => render_appearance_tab(
                                                ui,
                                                settings,
                                                system_dark_mode,
                                                palette,
                                            ),
                                            SettingsTab::Chats => {
                                                render_chats_tab(ui, settings, palette);
                                            }
                                            SettingsTab::Notifications => {
                                                render_notifications_tab(
                                                    ui, settings, palette, on_cmd,
                                                );
                                            }
                                            SettingsTab::Shortcuts => {
                                                render_shortcuts_tab(ui, palette);
                                            }
                                            SettingsTab::Privacy => {
                                                privacy.settings(ui, &paths.config_dir);
                                                render_privacy_tab(ui, paths, palette);
                                            }
                                            SettingsTab::Storage => render_storage_tab(
                                                ui, modal, paths, palette, on_cmd,
                                            ),
                                            SettingsTab::About => render_about_tab(
                                                ui,
                                                is_mock,
                                                thai_font_name,
                                                paths,
                                                palette,
                                            ),
                                        }
                                    });
                            });
                    },
                );
            });
        });

    if close_requested {
        modal.close();
    }

    *settings != snapshot
}

fn render_nav_tab_row(
    ui: &mut Ui,
    tab: SettingsTab,
    active: bool,
    palette: &LinePalette,
) -> bool {
    let desired = vec2(ui.available_width(), 36.0);
    let (rect, mut resp) = ui.allocate_exact_size(desired, Sense::click());
    let hovered = resp.hovered();

    let bg = if active {
        palette.selected_chat_bg
    } else if hovered {
        palette.hover_chat_bg
    } else {
        Color32::TRANSPARENT
    };
    if bg != Color32::TRANSPARENT {
        ui.painter()
            .rect_filled(rect, CornerRadius::same(10), bg);
    }

    let fg = if active {
        palette.accent
    } else if hovered {
        palette.primary_text
    } else {
        palette.muted_text
    };

    let icon_rect = Rect::from_center_size(
        egui::pos2(rect.left() + 20.0, rect.center().y),
        vec2(16.0, 16.0),
    );
    icons::paint_icon(ui.painter(), icon_rect, tab.icon(), fg, 1.6);

    let text_color = if active {
        palette.accent
    } else {
        palette.primary_text
    };
    ui.painter().text(
        egui::pos2(rect.left() + 38.0, rect.center().y),
        Align2::LEFT_CENTER,
        tab.label(),
        egui::FontId::proportional(13.5),
        text_color,
    );

    resp = resp.on_hover_cursor(CursorIcon::PointingHand);
    resp.clicked()
}

fn section_heading(ui: &mut Ui, title: &str, palette: &LinePalette) {
    ui.label(
        RichText::new(title)
            .small()
            .strong()
            .color(palette.muted_text),
    );
    ui.add_space(4.0);
}

fn render_segmented<T: Copy + PartialEq>(
    ui: &mut Ui,
    current: &mut T,
    options: &[(T, &str)],
    palette: &LinePalette,
) {
    ui.horizontal_wrapped(|ui| {
        for &(val, label) in options {
            let active = *current == val;
            let btn = Button::new(
                RichText::new(label)
                    .small()
                    .strong()
                    .color(if active {
                        palette.on_accent
                    } else {
                        palette.primary_text
                    }),
            )
            .fill(if active {
                palette.accent
            } else {
                palette.surface_subtle
            })
            .stroke(Stroke::new(
                1.0_f32,
                if active {
                    palette.accent
                } else {
                    palette.border
                },
            ))
            .corner_radius(CornerRadius::same(8))
            .min_size(vec2(72.0, 30.0));

            if ui.add(btn).clicked() {
                *current = val;
            }
        }
    });
}

#[allow(clippy::too_many_arguments)]
fn render_general_tab(
    ui: &mut Ui,
    modal: &mut SettingsModalState,
    settings: &mut UiSettings,
    display_name: &str,
    my_mid: &str,
    my_avatar_path: Option<&Path>,
    is_mock: bool,
    palette: &LinePalette,
    on_cmd: &mut dyn FnMut(UiCommand),
    close_requested: &mut bool,
) {
    section_heading(ui, "บัญชีที่เข้าสู่ระบบ", palette);
    Frame::new()
        .fill(palette.surface_subtle)
        .stroke(Stroke::new(1.0_f32, palette.border))
        .corner_radius(CornerRadius::same(12))
        .inner_margin(Margin::same(12))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                icons::render_avatar(ui, my_avatar_path, my_mid, display_name, 42.0);
                ui.add_space(6.0);
                ui.vertical(|ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.add(
                            Label::new(
                                RichText::new(display_name)
                                    .strong()
                                    .color(palette.primary_text),
                            )
                            .wrap(),
                        );
                        if is_mock {
                            Frame::new()
                                .fill(palette.warning_bg)
                                .corner_radius(CornerRadius::same(6))
                                .inner_margin(Margin::symmetric(6, 1))
                                .show(ui, |ui| {
                                    ui.label(
                                        RichText::new("MOCK")
                                            .size(10.0)
                                            .strong()
                                            .color(palette.warning_text),
                                    );
                                });
                        }
                    });
                    ui.add(
                        Label::new(
                            RichText::new(if is_mock {
                                "โหมดสาธิตออฟไลน์ (Mock Backend)"
                            } else {
                                "เชื่อมต่อ LINE Desktop แล้ว"
                            })
                            .small()
                            .color(palette.muted_text),
                        )
                        .wrap(),
                    );
                });
            });
        });

    ui.add_space(14.0);
    section_heading(ui, "การจัดวางหน้าต่าง", palette);
    ui.checkbox(&mut settings.compact_mode, "โหมดหน้าต่างกะทัดรัด (Compact Mode)");
    ui.checkbox(
        &mut settings.nav_rail_collapsed,
        "ซ่อนแถบนำทางด้านซ้ายสุด (Navigation Rail)",
    );

    ui.add_space(14.0);
    section_heading(ui, "เดสก์ท็อป Linux", palette);
    let status = &modal.desktop;
    ui.small(if !status.tray {
        "ไม่พบถาดระบบที่รองรับ StatusNotifierItem · ปิดหน้าต่างเพื่อออกตามปกติ"
    } else if !status.x11 {
        "ถาดระบบพร้อมใช้ · Wayland จัดการการย่อและเรียกหน้าต่างกลับ"
    } else {
        "ถาดระบบพร้อมใช้ · เลือก ออกจากโปรแกรม ในเมนูถาดระบบเพื่อปิดแอป"
    });
    ui.add_enabled_ui(status.tray && status.x11, |ui| {
        ui.checkbox(&mut settings.minimize_to_tray, "ซ่อนลงถาดระบบเมื่อย่อหน้าต่าง");
        ui.checkbox(&mut settings.close_to_tray, "ซ่อนลงถาดระบบเมื่อกดปิดหน้าต่าง");
    });
    ui.checkbox(
        &mut settings.tray_badge,
        "แสดงจำนวนข้อความที่ยังไม่ได้อ่านบนไอคอนถาดระบบ",
    );
    ui.add_enabled_ui(!is_mock, |ui| {
        ui.checkbox(&mut settings.autostart, "เปิด LINE_NUX เมื่อเข้าสู่ระบบ Linux");
    });
    ui.checkbox(
        &mut settings.global_shortcut,
        "เรียกหน้าต่างด้วย Ctrl+Alt+N หรือคีย์ที่เดสก์ท็อปกำหนด",
    );
    if settings.global_shortcut {
        ui.small(&status.shortcut);
    }
    ui.add_space(14.0);
    section_heading(ui, "การซิงค์ข้อมูล", palette);
    if ui
        .add(
            Button::new(RichText::new("รีเฟรชรายชื่อแชทเดี๋ยวนี้").color(palette.primary_text))
                .fill(palette.surface_subtle)
                .stroke(Stroke::new(1.0_f32, palette.border))
                .corner_radius(CornerRadius::same(8)),
        )
        .clicked()
    {
        on_cmd(UiCommand::RefreshChats);
    }

    ui.add_space(18.0);
    ui.separator();
    ui.add_space(10.0);

    section_heading(ui, "เซสชันบัญชี", palette);
    if !modal.confirm_logout {
        let logout_btn = Button::new(RichText::new("ออกจากระบบ").color(palette.error_text))
            .fill(palette.error_bg)
            .stroke(Stroke::new(1.0_f32, palette.error_text))
            .corner_radius(CornerRadius::same(8));
        if ui.add(logout_btn).clicked() {
            modal.confirm_logout = true;
        }
    } else {
        Frame::new()
            .fill(palette.error_bg)
            .stroke(Stroke::new(1.0_f32, palette.error_text))
            .corner_radius(CornerRadius::same(10))
            .inner_margin(Margin::same(10))
            .show(ui, |ui| {
                ui.add(
                    Label::new(
                        RichText::new("ยืนยันการออกจากระบบ? เซสชันปัจจุบันจะถูกล้าง")
                            .small()
                            .strong()
                            .color(palette.error_text),
                    )
                    .wrap(),
                );
                ui.add_space(6.0);
                ui.horizontal_wrapped(|ui| {
                    if ui
                        .add(
                            Button::new(RichText::new("ยืนยันออกจากระบบ").color(Color32::WHITE))
                                .fill(palette.notification)
                                .corner_radius(CornerRadius::same(8)),
                        )
                        .clicked()
                    {
                        on_cmd(UiCommand::Logout);
                        *close_requested = true;
                    }
                    if ui.button("ยกเลิก").clicked() {
                        modal.confirm_logout = false;
                    }
                });
            });
    }
}

fn render_appearance_tab(
    ui: &mut Ui,
    settings: &mut UiSettings,
    system_dark_mode: bool,
    palette: &LinePalette,
) {
    section_heading(ui, "โหมดสี (Theme Mode)", palette);
    let theme_opts = [
        (ThemeMode::Light, ThemeMode::Light.label()),
        (ThemeMode::Dark, ThemeMode::Dark.label()),
        (ThemeMode::System, ThemeMode::System.label()),
    ];
    render_segmented(ui, &mut settings.theme_mode, &theme_opts, palette);
    if settings.theme_mode == ThemeMode::System {
        ui.add_space(4.0);
        ui.add(
            Label::new(
                RichText::new(format!(
                    "ธีมระบบที่ตรวจพบตอนนี้: {}",
                    if system_dark_mode { "โหมดมืด" } else { "โหมดสว่าง" }
                ))
                .small()
                .color(palette.muted_text),
            )
            .wrap(),
        );
    }

    ui.add_space(16.0);
    section_heading(ui, "สีเน้นหลัก (Accent Color)", palette);
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = vec2(12.0, 10.0);
        for preset in AccentPreset::ALL {
            let active = settings.accent_preset == preset;
            let (rect, mut resp) = ui.allocate_exact_size(vec2(34.0, 34.0), Sense::click());
            let center = rect.center();
            if active {
                ui.painter().circle_stroke(
                    center,
                    16.0,
                    Stroke::new(2.0_f32, palette.primary_text),
                );
            }
            ui.painter().circle_filled(center, 12.0, preset.primary());
            if active {
                let check_rect = Rect::from_center_size(center, vec2(13.0, 13.0));
                icons::paint_icon(ui.painter(), check_rect, IconKind::Check, Color32::WHITE, 2.0);
            }
            resp = resp
                .on_hover_cursor(CursorIcon::PointingHand)
                .on_hover_text(preset.label());
            if resp.clicked() {
                settings.accent_preset = preset;
            }
        }
    });

    ui.add_space(16.0);
    section_heading(ui, "ขนาดตัวอักษร (Font Scale)", palette);
    let font_opts = [
        (FontScale::Compact, FontScale::Compact.label()),
        (FontScale::Standard, FontScale::Standard.label()),
        (FontScale::Large, FontScale::Large.label()),
    ];
    render_segmented(ui, &mut settings.font_scale, &font_opts, palette);

    ui.add_space(16.0);
    section_heading(ui, "การเคลื่อนไหว (Motion)", palette);
    ui.checkbox(
        &mut settings.animations_enabled,
        "เปิดแอนิเมชันลื่นไหล (Smooth Transitions)",
    );
}

fn render_chats_tab(ui: &mut Ui, settings: &mut UiSettings, palette: &LinePalette) {
    section_heading(ui, "ความหนาแน่นของรายการแชท", palette);
    let density_opts = [
        (ChatDensity::Comfortable, ChatDensity::Comfortable.label()),
        (ChatDensity::Compact, ChatDensity::Compact.label()),
    ];
    render_segmented(ui, &mut settings.chat_density, &density_opts, palette);

    ui.add_space(16.0);
    section_heading(ui, "การกรองรายชื่อแชท", palette);
    ui.checkbox(
        &mut settings.hide_empty_chats,
        "ซ่อนเพื่อนที่ยังไม่เคยมีประวัติการสนทนา",
    );

    ui.add_space(16.0);
    section_heading(ui, "ความกว้างแถบรายชื่อแชท (Sidebar Width)", palette);
    ui.horizontal_wrapped(|ui| {
        ui.add(
            Slider::new(
                &mut settings.sidebar_width,
                MIN_SIDEBAR_WIDTH..=MAX_SIDEBAR_WIDTH,
            )
            .suffix(" px")
            .step_by(2.0),
        );
        if ui.button("ค่าเริ่มต้น").clicked() {
            settings.sidebar_width = DEFAULT_SIDEBAR_WIDTH;
        }
    });
}

fn render_notifications_tab(
    ui: &mut Ui,
    settings: &mut UiSettings,
    palette: &LinePalette,
    on_cmd: &mut dyn FnMut(UiCommand),
) {
    section_heading(ui, "เสียงแจ้งเตือนข้อความเข้า", palette);
    ui.checkbox(
        &mut settings.notification_sound_enabled,
        "เปิดเสียงแจ้งเตือนเมื่อมีข้อความ LINE เข้า",
    );
    ui.add_space(8.0);

    ui.add_enabled_ui(settings.notification_sound_enabled, |ui| {
        ui.label(
            RichText::new("รูปแบบเสียง")
                .small()
                .color(palette.muted_text),
        );
        ui.add_space(4.0);
        let preset_opts = [
            (
                NotificationSoundPreset::LineChime,
                NotificationSoundPreset::LineChime.label(),
            ),
            (
                NotificationSoundPreset::SoftPop,
                NotificationSoundPreset::SoftPop.label(),
            ),
            (
                NotificationSoundPreset::ClassicBell,
                NotificationSoundPreset::ClassicBell.label(),
            ),
            (
                NotificationSoundPreset::System,
                NotificationSoundPreset::System.label(),
            ),
        ];
        render_segmented(
            ui,
            &mut settings.notification_sound_preset,
            &preset_opts,
            palette,
        );

        ui.add_space(10.0);
        ui.label(
            RichText::new("ระดับเสียงแจ้งเตือน")
                .small()
                .color(palette.muted_text),
        );
        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            let mut vol_pct =
                (settings.notification_sound_volume.clamp(0.0, 1.0) * 100.0).round() as u32;
            if ui
                .add(Slider::new(&mut vol_pct, 0..=100).suffix("%"))
                .changed()
            {
                settings.notification_sound_volume = vol_pct as f32 / 100.0;
            }
            if ui
                .add(
                    Button::new(RichText::new("ทดสอบเสียง").color(palette.primary_text))
                        .fill(palette.surface_subtle)
                        .stroke(Stroke::new(1.0_f32, palette.border))
                        .corner_radius(CornerRadius::same(8)),
                )
                .clicked()
            {
                on_cmd(UiCommand::PlayTestNotificationSound {
                    preset: settings.notification_sound_preset,
                    volume: settings.notification_sound_volume,
                });
            }
        });

        ui.add_space(8.0);
    });

    ui.add_space(8.0);
    ui.checkbox(
        &mut settings.mute_active_chat_sound,
        "ปิดเสียงและการแจ้งเตือนสำหรับห้องแชทที่กำลังเปิดดูอยู่",
    );

    ui.add_space(16.0);
    section_heading(ui, "การแจ้งเตือนเดสก์ท็อป (Linux)", palette);
    ui.checkbox(
        &mut settings.desktop_notifications_enabled,
        "แสดงการแจ้งเตือนบนเดสก์ท็อปเมื่อมีข้อความเข้า",
    );
    ui.add_space(6.0);
    ui.add_enabled_ui(settings.desktop_notifications_enabled, |ui| {
        ui.checkbox(
            &mut settings.hide_notification_preview,
            "ซ่อนเนื้อหาข้อความในการแจ้งเตือนเดสก์ท็อป (แสดงเฉพาะ \"มีข้อความใหม่\")",
        );
        ui.add_space(8.0);
        if ui
            .add(
                Button::new(
                    RichText::new("ทดสอบแจ้งเตือนเดสก์ท็อป").color(palette.primary_text),
                )
                .fill(palette.surface_subtle)
                .stroke(Stroke::new(1.0_f32, palette.border))
                .corner_radius(CornerRadius::same(8)),
            )
            .clicked()
        {
            on_cmd(UiCommand::PlayTestDesktopNotification);
        }
    });

    ui.add_space(16.0);
    section_heading(ui, "การแจ้งเตือนภายในแอป", palette);
    ui.checkbox(
        &mut settings.in_app_toasts,
        "แสดงข้อความแจ้งเตือนแบบ Toast มุมขวาบน",
    );
    ui.add_space(8.0);
    ui.add(
        Label::new(
            RichText::new(
                "หมายเหตุ: การแจ้งเตือนข้อผิดพลาดสำคัญ (Error Toast) จะยังคงแสดงเสมอเพื่อความปลอดภัยของข้อมูล",
            )
            .small()
            .color(palette.muted_text),
        )
        .wrap(),
    );
}

fn render_shortcuts_tab(ui: &mut Ui, palette: &LinePalette) {
    section_heading(ui, "คีย์ลัดการใช้งานบนเดสก์ท็อป", palette);
    let shortcuts = [
        ("Ctrl + L", "ล็อกแอปเมื่อเปิดใช้ App Lock"),
        ("Ctrl + Shift + P", "เปิดหรือปิดโหมดส่วนตัว"),
        ("Ctrl + K", "เปิด/ปิด Quick Switcher เพื่อสลับห้องแชทอย่างรวดเร็ว"),
        ("Ctrl + F", "โฟกัสช่องค้นหาแชทและข้อความ (SQLite FTS5)"),
        ("Ctrl + Shift + F", "เปิดหน้าต่างค้นหาข้อความขั้นสูง"),
        ("Ctrl + G", "เปิดแกลเลอรีสื่อของห้องแชทปัจจุบัน"),
        ("Ctrl + D", "เปิด/ปิดหน้าต่างดาวน์โหลด"),
        ("Ctrl + B", "เปิด/ปิดหน้าต่างข้อความที่บันทึกไว้"),
        ("Ctrl + J", "เปิด/ปิดหน้าต่างข้อความตอบกลับสำเร็จรูป"),
        ("Ctrl + Shift + A", "เปิดหน้าต่างงานอัตโนมัติ (ตั้งเวลาส่ง/เตือนฉัน)"),
        ("Ctrl + Shift + S", "แคปภาพหน้าจอสำหรับส่งในห้องแชทที่เปิดอยู่"),
        ("Ctrl + W", "ปิดแท็บแชทปัจจุบัน (เฉพาะแท็บที่ไม่ได้ปักหมุด)"),
        ("Ctrl + Tab", "สลับไปยังแท็บแชทถัดไป"),
        ("Ctrl + Shift + Tab", "สลับไปยังแท็บแชทก่อนหน้า"),
        ("Alt + ↑ / Alt + ↓", "เลื่อนเลือกแชทก่อนหน้า/ถัดไปในรายการ"),
        ("Enter / Shift + Enter", "ส่งข้อความ / ขึ้นบรรทัดใหม่ในช่องพิมพ์"),
        ("Esc", "ปิดหน้าต่างป๊อปอัป, ภาพตัวอย่าง, หรือตัวเลือกสติกเกอร์"),
    ];

    for (combo, desc) in shortcuts {
        Frame::new()
            .fill(palette.surface_subtle)
            .corner_radius(CornerRadius::same(8))
            .inner_margin(Margin::symmetric(10, 7))
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    Frame::new()
                        .fill(palette.card_bg)
                        .stroke(Stroke::new(1.0_f32, palette.border))
                        .corner_radius(CornerRadius::same(6))
                        .inner_margin(Margin::symmetric(7, 2))
                        .show(ui, |ui| {
                            ui.label(
                                RichText::new(combo)
                                    .small()
                                    .monospace()
                                    .strong()
                                    .color(palette.primary_text),
                            );
                        });
                    ui.add_space(6.0);
                    ui.add(Label::new(RichText::new(desc).small().color(palette.muted_text)).wrap());
                });
            });
        ui.add_space(4.0);
    }
}

fn render_privacy_tab(ui: &mut Ui, paths: &AppPaths, palette: &LinePalette) {
    section_heading(ui, "การเข้ารหัสข้อความ (E2EE)", palette);
    Frame::new()
        .fill(palette.surface_subtle)
        .stroke(Stroke::new(1.0_f32, palette.border))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::same(12))
        .show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                let (icon_rect, _) = ui.allocate_exact_size(vec2(18.0, 18.0), Sense::hover());
                icons::paint_icon(ui.painter(), icon_rect, IconKind::Lock, palette.e2ee_badge, 1.7);
                ui.add(
                    Label::new(
                        RichText::new("รองรับการเข้ารหัส Letter Sealing (E2EE)")
                            .strong()
                            .color(palette.e2ee_badge),
                    )
                    .wrap(),
                );
            });
            ui.add_space(4.0);
            ui.add(
                Label::new(
                    RichText::new(
                        "ข้อความในห้องแชทที่เปิด E2EE จะถูกเข้ารหัสและถอดรหัสบนเครื่องของคุณโดยตรง",
                    )
                    .small()
                    .color(palette.muted_text),
                )
                .wrap(),
            );
        });

    ui.add_space(14.0);
    section_heading(ui, "ความปลอดภัยของไฟล์เซสชันและฐานข้อมูล", palette);
    ui.add(
        Label::new(
            RichText::new(format!("ไฟล์เซสชัน (0o600): {}", paths.session_path.display()))
                .small()
                .monospace()
                .color(palette.primary_text),
        )
        .wrap(),
    );
    ui.add_space(4.0);
    ui.add(
        Label::new(
            RichText::new(format!("ฐานข้อมูลภายในเครื่อง: {}", paths.db_path.display()))
                .small()
                .monospace()
                .color(palette.muted_text),
        )
        .wrap(),
    );
}

fn render_storage_tab(
    ui: &mut Ui,
    modal: &mut SettingsModalState,
    paths: &AppPaths,
    palette: &LinePalette,
    on_cmd: &mut dyn FnMut(UiCommand),
) {
    modal.poll_storage_scan(ui.ctx());
    if modal.cached_storage_bytes.is_none() && modal.storage_stats_rx.is_none() {
        modal.start_storage_scan(paths, ui.ctx());
    }
    let scanning = modal.storage_stats_rx.is_some();

    section_heading(ui, "สรุปการใช้พื้นที่บนดิสก์", palette);
    Frame::new()
        .fill(palette.surface_subtle)
        .stroke(Stroke::new(1.0_f32, palette.border))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::same(12))
        .show(ui, |ui| {
            if let Some(stats) = modal.cached_storage_bytes {
                let rows = [
                    ("ฐานข้อมูลแชท (SQLite)", stats.db_bytes),
                    ("แคชรูปโปรไฟล์ (Avatars)", stats.avatars_bytes),
                    ("แคชรูปภาพ (Images)", stats.images_bytes),
                    ("แคชสติกเกอร์ (Stickers)", stats.stickers_bytes),
                    ("แคชไฟล์และวิดีโอ (Files)", stats.files_bytes),
                ];
                for (label, bytes) in rows {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(label).small().color(palette.primary_text));
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.label(
                                RichText::new(format_bytes(bytes))
                                    .small()
                                    .monospace()
                                    .strong()
                                    .color(palette.muted_text),
                            );
                        });
                    });
                    ui.add_space(4.0);
                }
                ui.separator();
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("รวมแคชสื่อทั้งหมด")
                            .small()
                            .strong()
                            .color(palette.primary_text),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(
                            RichText::new(format_bytes(stats.total_cache_bytes()))
                                .small()
                                .monospace()
                                .strong()
                                .color(palette.accent),
                        );
                    });
                });
            } else {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(
                        RichText::new("กำลังคำนวณพื้นที่จัดเก็บ...")
                            .small()
                            .color(palette.muted_text),
                    );
                });
            }
        });

    ui.add_space(12.0);
    if !modal.confirm_clear_cache {
        ui.horizontal_wrapped(|ui| {
            if ui
                .add_enabled(
                    !scanning,
                    Button::new(RichText::new("คำนวณใหม่").color(palette.primary_text))
                        .fill(palette.surface_subtle)
                        .stroke(Stroke::new(1.0_f32, palette.border))
                        .corner_radius(CornerRadius::same(8)),
                )
                .clicked()
            {
                modal.start_storage_scan(paths, ui.ctx());
            }

            if ui
                .add(
                    Button::new(RichText::new("ล้างแคชสื่อ").color(palette.error_text))
                        .fill(palette.error_bg)
                        .stroke(Stroke::new(1.0_f32, palette.error_text))
                        .corner_radius(CornerRadius::same(8)),
                )
                .clicked()
            {
                modal.confirm_clear_cache = true;
            }
        });
    } else {
        Frame::new()
            .fill(palette.error_bg)
            .stroke(Stroke::new(1.0_f32, palette.error_text))
            .corner_radius(CornerRadius::same(10))
            .inner_margin(Margin::same(10))
            .show(ui, |ui| {
                ui.add(
                    Label::new(
                        RichText::new("ยืนยันการล้างแคชสื่อทั้งหมด? ประวัติแชทและการเข้าสู่ระบบจะไม่ถูกลบ")
                            .small()
                            .strong()
                            .color(palette.error_text),
                    )
                    .wrap(),
                );
                ui.add_space(6.0);
                ui.horizontal_wrapped(|ui| {
                    if ui
                        .add(
                            Button::new(RichText::new("ยืนยันล้างแคช").color(Color32::WHITE))
                                .fill(palette.notification)
                                .corner_radius(CornerRadius::same(8)),
                        )
                        .clicked()
                    {
                        modal.confirm_clear_cache = false;
                        on_cmd(UiCommand::ClearMediaCache);
                    }
                    if ui.button("ยกเลิก").clicked() {
                        modal.confirm_clear_cache = false;
                    }
                });
            });
    }

    ui.add_space(8.0);
    ui.add(
        Label::new(
            RichText::new(
                "การล้างแคชสื่อจะลบเฉพาะไฟล์ภาพ สติกเกอร์ และไฟล์ดาวน์โหลดชั่วคราว โดยไม่กระทบประวัติแชทหรือการเข้าสู่ระบบ",
            )
            .small()
            .color(palette.muted_text),
        )
        .wrap(),
    );
}

fn render_about_tab(
    ui: &mut Ui,
    is_mock: bool,
    thai_font_name: Option<&str>,
    paths: &AppPaths,
    palette: &LinePalette,
) {
    Frame::new()
        .fill(palette.surface_subtle)
        .stroke(Stroke::new(1.0_f32, palette.border))
        .corner_radius(CornerRadius::same(12))
        .inner_margin(Margin::same(14))
        .show(ui, |ui| {
            ui.add(
                Label::new(
                    RichText::new(format!("LINE_NUX v{}", env!("CARGO_PKG_VERSION")))
                        .heading()
                        .strong()
                        .color(palette.primary_text),
                )
                .wrap(),
            );
            ui.add_space(4.0);
            ui.add(
                Label::new(
                    RichText::new("Native Linux Desktop LINE Messenger เขียนด้วย Rust + egui")
                        .small()
                        .color(palette.muted_text),
                )
                .wrap(),
            );
            ui.add_space(10.0);

            let info_rows = [
                ("โหมดการทำงาน", if is_mock { "Mock Demo" } else { "Live" }),
                (
                    "ฟอนต์ภาษาไทย",
                    thai_font_name.unwrap_or("ไม่ได้โหลดฟอนต์เพิ่มเติม (System Default)"),
                ),
            ];
            for (k, v) in info_rows {
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new(format!("{k}:"))
                            .small()
                            .strong()
                            .color(palette.muted_text),
                    );
                    ui.add(Label::new(RichText::new(v).small().color(palette.primary_text)).wrap());
                });
            }
            ui.add_space(6.0);
            ui.add(
                Label::new(
                    RichText::new(format!("Config: {}", paths.config_dir.display()))
                        .small()
                        .monospace()
                        .color(palette.muted_text),
                )
                .wrap(),
            );
            ui.add(
                Label::new(
                    RichText::new(format!("Data: {}", paths.data_dir.display()))
                        .small()
                        .monospace()
                        .color(palette.muted_text),
                )
                .wrap(),
            );
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ui_settings_save_load_roundtrip_and_sanitizes_sidebar_width() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let cfg = UiSettings {
            theme_mode: ThemeMode::System,
            accent_preset: AccentPreset::Emerald,
            font_scale: FontScale::Large,
            chat_density: ChatDensity::Compact,
            compact_mode: true,
            sidebar_width: 999.0,
            nav_rail_collapsed: true,
            animations_enabled: false,
            hide_empty_chats: false,
            in_app_toasts: false,
            notification_sound_enabled: false,
            notification_sound_preset: NotificationSoundPreset::ClassicBell,
            notification_sound_volume: 1.75,
            mute_active_chat_sound: true,
            desktop_notifications_enabled: false,
            hide_notification_preview: true,
            close_to_tray: true,
            minimize_to_tray: true,
            global_shortcut: true,
            ..Default::default()
        };
        cfg.save(tmp.path())?;

        let loaded = UiSettings::load(tmp.path());
        assert!(loaded.close_to_tray && loaded.minimize_to_tray && loaded.global_shortcut);
        assert_eq!(loaded.theme_mode, ThemeMode::System);
        assert_eq!(loaded.accent_preset, AccentPreset::Emerald);
        assert_eq!(loaded.font_scale, FontScale::Large);
        assert_eq!(loaded.chat_density, ChatDensity::Compact);
        assert!(loaded.compact_mode);
        assert_eq!(loaded.sidebar_width, MAX_SIDEBAR_WIDTH);
        assert!(loaded.nav_rail_collapsed);
        assert!(!loaded.animations_enabled);
        assert!(!loaded.hide_empty_chats);
        assert!(!loaded.in_app_toasts);
        assert!(!loaded.notification_sound_enabled);
        assert_eq!(
            loaded.notification_sound_preset,
            NotificationSoundPreset::ClassicBell
        );
        assert_eq!(loaded.notification_sound_volume, 1.0);
        assert!(loaded.mute_active_chat_sound);

        let sound_cfg = loaded.notification_sound_config();
        assert!(!sound_cfg.enabled);
        assert_eq!(sound_cfg.preset, NotificationSoundPreset::ClassicBell);
        assert_eq!(sound_cfg.volume, 1.0);
        assert!(sound_cfg.mute_active_chat);

        let too_small = UiSettings {
            sidebar_width: 40.0,
            notification_sound_volume: -0.5,
            ..Default::default()
        }
        .sanitized();
        assert_eq!(too_small.sidebar_width, MIN_SIDEBAR_WIDTH);
        assert_eq!(too_small.notification_sound_volume, 0.0);

        let nan_width = UiSettings {
            sidebar_width: f32::NAN,
            notification_sound_volume: f32::NAN,
            ..Default::default()
        }
        .sanitized();
        assert_eq!(nan_width.sidebar_width, DEFAULT_SIDEBAR_WIDTH);
        assert_eq!(nan_width.notification_sound_volume, 0.8);

        // Missing directory/file returns default cleanly
        let missing = UiSettings::load(&tmp.path().join("nonexistent"));
        assert_eq!(missing, UiSettings::default());
        Ok(())
    }

    #[test]
    fn effective_dark_mode_respects_theme_mode() {
        let light = UiSettings {
            theme_mode: ThemeMode::Light,
            ..Default::default()
        };
        assert!(!light.effective_dark_mode(true));
        assert!(!light.effective_dark_mode(false));

        let dark = UiSettings {
            theme_mode: ThemeMode::Dark,
            ..Default::default()
        };
        assert!(dark.effective_dark_mode(true));
        assert!(dark.effective_dark_mode(false));

        let system = UiSettings {
            theme_mode: ThemeMode::System,
            ..Default::default()
        };
        assert!(system.effective_dark_mode(true));
        assert!(!system.effective_dark_mode(false));
    }

    #[test]
    fn storage_stats_and_clear_media_cache_preserve_db_and_session() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let paths = AppPaths::from_base_dirs(
            tmp.path().join("data"),
            tmp.path().join("cache"),
            tmp.path().join("config"),
        );
        paths.ensure_dirs()?;

        std::fs::write(&paths.db_path, vec![1u8; 128])?;
        std::fs::write(&paths.session_path, b"{\"token\":\"secret\"}")?;
        std::fs::write(paths.avatars_dir.join("a.png"), vec![2u8; 64])?;
        std::fs::write(paths.images_dir.join("i.jpg"), vec![3u8; 256])?;
        std::fs::write(paths.stickers_dir.join("s.png"), vec![4u8; 32])?;
        std::fs::write(paths.files_dir.join("f.pdf"), vec![5u8; 512])?;

        let before = compute_storage_stats(&paths);
        assert_eq!(before.db_bytes, 128);
        assert_eq!(before.avatars_bytes, 64);
        assert_eq!(before.images_bytes, 256);
        assert_eq!(before.stickers_bytes, 32);
        assert_eq!(before.files_bytes, 512);
        assert_eq!(before.total_cache_bytes(), 64 + 256 + 32 + 512);

        let freed = clear_media_cache(&paths)?;
        assert_eq!(freed, 64 + 256 + 32 + 512);

        // Directories still exist, media cache is empty, DB and session are untouched.
        assert!(paths.avatars_dir.is_dir());
        assert!(paths.images_dir.is_dir());
        assert!(paths.stickers_dir.is_dir());
        assert!(paths.files_dir.is_dir());
        assert!(paths.db_path.is_file());
        assert!(paths.session_path.is_file());

        let after = compute_storage_stats(&paths);
        assert_eq!(after.db_bytes, 128);
        assert_eq!(after.total_cache_bytes(), 0);
        Ok(())
    }

    #[test]
    fn settings_modal_fits_within_viewport_for_all_tabs() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let long_base = tmp
            .path()
            .join("very_long_nested_directory_name_to_stress_wrapping_in_settings_modal")
            .join("line_nux_desktop_profile_subdirectory");
        let paths = AppPaths::from_base_dirs(
            long_base.join("data"),
            long_base.join("cache"),
            long_base.join("config"),
        );
        paths.ensure_dirs()?;

        let palette = LinePalette::for_theme(false);

        for viewport_size in [vec2(1024.0, 768.0), vec2(760.0, 520.0)] {
            let screen_rect = Rect::from_min_size(egui::pos2(0.0, 0.0), viewport_size);
            let expected_size = compute_settings_modal_size(viewport_size);
            assert!(expected_size.x <= screen_rect.width());
            assert!(expected_size.y <= screen_rect.height());

            for tab in SettingsTab::ALL {
                let ctx = egui::Context::default();
                let mut modal = SettingsModalState {
                    open: true,
                    active_tab: tab,
                    confirm_logout: tab == SettingsTab::General,
                    confirm_clear_cache: false,
                    desktop: Default::default(),
                    storage_stats_rx: None,
                    cached_storage_bytes: Some(StorageStats {
                        db_bytes: 1_500_000,
                        avatars_bytes: 256_000,
                        images_bytes: 4_200_000,
                        stickers_bytes: 512_000,
                        files_bytes: 8_400_000,
                    }),
                };
                let mut settings = UiSettings {
                    theme_mode: ThemeMode::System,
                    ..Default::default()
                };

                // Run two frames so anchored window placement and layout settle completely.
                for _ in 0..2 {
                    let raw_input = egui::RawInput {
                        screen_rect: Some(screen_rect),
                        ..Default::default()
                    };
                    let _ = ctx.run(raw_input, |ctx| {
                        let mut on_cmd = |_cmd: UiCommand| {};
                        let mut on_toast = |_msg: String, _kind: ToastKind| {};
                        render_settings_modal(
                            ctx,
                            &mut modal,
                            &mut super::super::privacy::Privacy::load(&paths.config_dir),
                            &mut settings,
                            true,
                            "ผู้ใช้ทดสอบที่มีชื่อยาวมากเป็นพิเศษสำหรับทดสอบการตัดบรรทัดในหน้าต่างตั้งค่า",
                            "u_test_mid_0123456789abcdef",
                            None,
                            true,
                            Some("Noto Sans Thai UI Regular /usr/share/fonts/truetype/noto/NotoSansThai-Regular.ttf"),
                            &paths,
                            &palette,
                            &mut on_cmd,
                            &mut on_toast,
                        );
                    });
                }

                let rect = ctx
                    .memory(|m| m.area_rect(Id::new("settings_modal_card")))
                    .ok_or_else(|| {
                        anyhow::anyhow!(
                            "missing settings_modal_card area rect for tab {:?} at {:?}",
                            tab,
                            viewport_size
                        )
                    })?;

                // Allow 2px tolerance for the 1px window border stroke on opposite edges.
                assert!(
                    rect.width() <= expected_size.x + 2.0,
                    "tab {tab:?} at {viewport_size:?}: width {} exceeds expected modal width {}",
                    rect.width(),
                    expected_size.x
                );
                assert!(
                    rect.height() <= expected_size.y + 2.0,
                    "tab {tab:?} at {viewport_size:?}: height {} exceeds expected modal height {}",
                    rect.height(),
                    expected_size.y
                );
                assert!(
                    rect.width() <= screen_rect.width(),
                    "tab {tab:?} at {viewport_size:?}: width {} exceeds viewport width {}",
                    rect.width(),
                    screen_rect.width()
                );
                assert!(
                    rect.height() <= screen_rect.height(),
                    "tab {tab:?} at {viewport_size:?}: height {} exceeds viewport height {}",
                    rect.height(),
                    screen_rect.height()
                );
                assert!(
                    rect.min.x >= screen_rect.min.x,
                    "tab {tab:?} at {viewport_size:?}: min.x {} < 0.0",
                    rect.min.x
                );
                assert!(
                    rect.min.y >= screen_rect.min.y,
                    "tab {tab:?} at {viewport_size:?}: min.y {} < 0.0",
                    rect.min.y
                );
                assert!(
                    rect.max.x <= screen_rect.max.x,
                    "tab {tab:?} at {viewport_size:?}: max.x {} > {}",
                    rect.max.x,
                    screen_rect.max.x
                );
                assert!(
                    rect.max.y <= screen_rect.max.y,
                    "tab {tab:?} at {viewport_size:?}: max.y {} > {}",
                    rect.max.y,
                    screen_rect.max.y
                );
            }
        }
        Ok(())
    }

    #[test]
    fn legacy_settings_json_defaults_desktop_notification_fields() -> Result<()> {
        let legacy_json = r#"{
            "theme_mode": "Dark",
            "sidebar_width": 340.0,
            "notification_sound_enabled": true
        }"#;
        let parsed: UiSettings = serde_json::from_str(legacy_json)?;
        assert!(parsed.desktop_notifications_enabled);
        assert!(!parsed.hide_notification_preview);
        let cfg = parsed.desktop_notification_config();
        assert!(cfg.enabled);
        assert!(!cfg.hide_preview);
        assert!(!cfg.mute_active_chat);
        Ok(())
    }
}
