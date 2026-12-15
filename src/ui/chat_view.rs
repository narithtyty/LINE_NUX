use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::Sender;

use chrono::{Datelike, Local, NaiveDate, TimeZone, Utc};
use egui::{
    epaint::Shadow, pos2, vec2, Align, Align2, Area, Button, CentralPanel, Color32, Context,
    CornerRadius, CursorIcon, FontId, Frame, Grid, Id, Image, Key, Label, LayerId, Layout, Margin,
    Modifiers, Order, PopupCloseBehavior, Rect, RichText, ScrollArea, Sense, Shape, SidePanel,
    Stroke, StrokeKind, TextEdit, TopBottomPanel, Ui, UiBuilder, Window,
};
use tracing::warn;

use crate::domain::{
    extract_flex_plain_text, format_call_label, ChatMessage, ChatSummary, ChatType, MediaKind,
    MessageContent, StickerPack, UiCommand,
};
use crate::ui::chat_list::{avatar_color, initial_char};
use crate::ui::emoji::{self, ColorEmojiCache};
use crate::ui::icons::{self, IconKind};
use crate::ui::tab_bar::TabBarAction;
use crate::ui::theme::{ChatDensity, LinePalette};
use crate::ui::{file_uri, flex_view, format_time_hm, sticker_picker, ToastKind};

const GROUPING_WINDOW_MS: i64 = 180_000;

const COMPOSER_PANEL_PAD_X: i8 = 14;
const COMPOSER_PANEL_PAD_Y: i8 = 10;
const COMPOSER_CAPSULE_PAD_X: i8 = 14;
const COMPOSER_CAPSULE_PAD_Y: i8 = 8;
const COMPOSER_MIN_ROW_H: f32 = 44.0;
const COMPOSER_MIN_SCROLL_H: f32 = 26.0;
const COMPOSER_MAX_SCROLL_H: f32 = 144.0;
const COMPOSER_TOOLBAR_W: f32 = 5.0 * 34.0 + 4.0 * 4.0;
const COMPOSER_SEND_BTN_D: f32 = 42.0;
const COMPOSER_ROW_GAP: f32 = 8.0;
const COMPOSER_TEXT_MARGIN: Margin = Margin::symmetric(4, 2);

const THAI_SHORT_MONTHS: [&str; 12] = [
    "ม.ค.", "ก.พ.", "มี.ค.", "เม.ย.", "พ.ค.", "มิ.ย.", "ก.ค.", "ส.ค.", "ก.ย.", "ต.ค.", "พ.ย.",
    "ธ.ค.",
];

/// Format a media duration in milliseconds as `M:SS` or `H:MM:SS`.
pub fn format_duration_ms(ms: u64) -> String {
    let total_secs = ms / 1000;
    let hours = total_secs / 3600;
    let mins = (total_secs % 3600) / 60;
    let secs = total_secs % 60;
    if hours > 0 {
        format!("{hours}:{mins:02}:{secs:02}")
    } else {
        format!("{mins}:{secs:02}")
    }
}

/// Format a byte count into a human-readable size string (e.g. `"1.4 MB"`).
pub fn format_file_size(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;

    let b = bytes as f64;
    if b >= GB {
        format!("{:.1} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

fn open_local_file(path: &Path, on_toast: &mut dyn FnMut(String, ToastKind)) {
    if let Err(err) = Command::new("xdg-open").arg(path).spawn() {
        warn!("Failed to launch xdg-open for {}: {err}", path.display());
        on_toast(format!("เปิดไฟล์ไม่สำเร็จ: {err}"), ToastKind::Error);
    }
}

/// Return `true` if `path` has a supported image extension (`.png`, `.jpg`, `.jpeg`, `.webp`).
pub fn is_supported_image_path(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| matches!(ext.to_ascii_lowercase().as_str(), "png" | "jpg" | "jpeg" | "webp"))
        .unwrap_or(false)
}

/// Return `true` if `bytes` begins with a valid 8-byte PNG signature and has payload bytes.
pub fn is_valid_png_bytes(bytes: &[u8]) -> bool {
    bytes.len() > 8 && bytes.starts_with(b"\x89PNG\r\n\x1a\n")
}

/// State for the full-screen image preview lightbox modal (path + zoom scale).
#[derive(Debug, Clone, PartialEq)]
pub struct ImagePreviewState {
    pub path: Option<PathBuf>,
    pub zoom: f32,
}

impl Default for ImagePreviewState {
    fn default() -> Self {
        Self {
            path: None,
            zoom: 1.0,
        }
    }
}

impl ImagePreviewState {
    /// Open `path` in the image preview lightbox and reset zoom to 100%.
    pub fn open(&mut self, path: PathBuf) {
        self.path = Some(path);
        self.zoom = 1.0;
    }

    /// Close the image preview lightbox and reset zoom to 100%.
    pub fn close(&mut self) {
        self.path = None;
        self.zoom = 1.0;
    }
}

/// Clamp image preview zoom scale between 50% (`0.5`) and 300% (`3.0`).
pub fn clamp_preview_zoom(zoom: f32) -> f32 {
    zoom.clamp(0.5, 3.0)
}

const EMOJI_CATEGORIES: [(&str, &[&str]); 4] = [
    (
        "ยอดนิยม",
        &[
            "😀", "😃", "😄", "😁", "😆", "😅", "🤣", "😂", "🙂", "😊", "😇", "🥰", "😍", "🤩",
            "😘", "😋", "😜", "🤪", "😎", "🥳", "🤔", "🤗", "🤭", "😌", "😴", "😢", "😭", "😤",
            "😱", "🤯", "🙏", "🔥",
        ],
    ),
    (
        "ท่าทาง",
        &[
            "👍", "👎", "👏", "🙌", "👐", "🤲", "🤝", "🙏", "✌️", "🤞", "🤟", "🤘", "👌", "🤌",
            "🤏", "👈", "👉", "👆", "👇", "☝️", "✋", "🤚", "🖐️", "🖖", "👋", "🤙", "💪", "🫶",
            "🫡", "✍️", "👀", "🎉",
        ],
    ),
    (
        "หัวใจ",
        &[
            "❤️", "🧡", "💛", "💚", "💙", "💜", "🖤", "🤍", "🤎", "🩷", "🩵", "🩶", "💔", "❤️‍🔥",
            "💕", "💞", "💓", "💗", "💖", "💘", "💝", "💟", "✨", "🌟", "💫", "🌸", "🌹", "🍀",
            "☀️", "🌈", "🎵", "🎁",
        ],
    ),
    (
        "งาน",
        &[
            "💼", "💻", "🖥️", "⌨️", "📱", "📧", "📨", "📝", "📋", "📌", "📍", "📎", "📁", "📂",
            "📊", "📈", "📉", "📅", "⏰", "⏳", "✅", "❌", "⚠️", "🚀", "🛠️", "⚙️", "🔒", "🔑",
            "💡", "☕", "🦀", "🐧",
        ],
    ),
];

/// A pending local image or general file staged for sending in a chat tab.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StagedAttachment {
    Image(PathBuf),
    File(PathBuf),
}

impl StagedAttachment {
    /// Classify `path` as an [`Self::Image`] when it has a supported image extension,
    /// otherwise as a general [`Self::File`].
    pub fn from_path(path: PathBuf) -> Self {
        if is_supported_image_path(&path) {
            Self::Image(path)
        } else {
            Self::File(path)
        }
    }

    /// Return the underlying local filesystem path.
    pub fn path(&self) -> &Path {
        match self {
            Self::Image(p) | Self::File(p) => p.as_path(),
        }
    }
}

/// Format a millisecond UNIX timestamp into a Thai date divider label relative to `today`.
///
/// Returns `"วันนี้"`, `"เมื่อวาน"`, `"14 ธ.ค."`, or `"14 ธ.ค. 2025"`.
pub fn format_date_divider(ms: i64, today: NaiveDate) -> String {
    if ms <= 0 {
        return String::new();
    }
    let Some(dt) = Local.timestamp_millis_opt(ms).single() else {
        return String::new();
    };
    let date = dt.date_naive();
    if date == today {
        return "วันนี้".to_string();
    }
    if today.pred_opt() == Some(date) {
        return "เมื่อวาน".to_string();
    }
    let month_th = THAI_SHORT_MONTHS[date.month0() as usize];
    if date.year() == today.year() {
        format!("{} {}", date.day(), month_th)
    } else {
        format!("{} {} {}", date.day(), month_th, date.year())
    }
}

/// Return `true` when `curr` should visually burst-group with `prev`.
///
/// Messages group if they share direction and sender, arrive within 3 minutes (`180_000` ms)
/// in non-decreasing order, and fall on the same local calendar date.
pub fn should_group_with_previous(prev: &ChatMessage, curr: &ChatMessage) -> bool {
    if matches!(prev.content, MessageContent::ChatEvent { .. })
        || matches!(curr.content, MessageContent::ChatEvent { .. })
    {
        return false;
    }
    if prev.is_outgoing != curr.is_outgoing || prev.sender_mid != curr.sender_mid {
        return false;
    }
    if curr.created_at < prev.created_at || curr.created_at - prev.created_at > GROUPING_WINDOW_MS {
        return false;
    }
    match (
        Local.timestamp_millis_opt(prev.created_at).single(),
        Local.timestamp_millis_opt(curr.created_at).single(),
    ) {
        (Some(prev_dt), Some(curr_dt)) => prev_dt.date_naive() == curr_dt.date_naive(),
        _ => false,
    }
}

fn local_date_of(ms: i64) -> Option<NaiveDate> {
    if ms <= 0 {
        return None;
    }
    Local
        .timestamp_millis_opt(ms)
        .single()
        .map(|dt| dt.date_naive())
}

/// Per-chat transient conversation view state (in-chat search, info drawer, emoji picker, scroll position).
#[derive(Debug, Default, Clone)]
pub struct ChatViewState {
    pub in_chat_search_open: bool,
    pub in_chat_search_query: String,
    pub in_chat_search_match_idx: usize,
    pub info_panel_open: bool,
    pub emoji_picker_open: bool,
    pub emoji_picker_tab: usize,
    pub is_scrolled_up: bool,
    pub unread_while_scrolled_up: u32,
    pub jump_to_bottom_requested: bool,
}

impl ChatViewState {
    /// Update unread-while-scrolled-up counter and scroll state when a message arrives.
    ///
    /// Returns `true` if the timeline should force-scroll to the bottom.
    pub fn on_message_received(&mut self, is_outgoing: bool) -> bool {
        if is_outgoing {
            self.is_scrolled_up = false;
            self.unread_while_scrolled_up = 0;
            self.jump_to_bottom_requested = true;
            true
        } else if self.is_scrolled_up {
            self.unread_while_scrolled_up = self.unread_while_scrolled_up.saturating_add(1);
            false
        } else {
            false
        }
    }

    /// Update scroll-up status from timeline metrics (`max_offset` and current `offset_y`).
    pub fn record_scroll_position(&mut self, max_offset: f32, offset_y: f32) {
        let distance_from_bottom = (max_offset - offset_y).max(0.0);
        self.is_scrolled_up = max_offset > 40.0 && distance_from_bottom > 110.0;
        if !self.is_scrolled_up {
            self.unread_while_scrolled_up = 0;
            self.jump_to_bottom_requested = false;
        }
    }
}

/// Action emitted by [`render_chat_view`] for parent workspace coordination.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChatViewAction {
    BackToList,
    Tab(TabBarAction),
}

/// Find indices of messages in `messages` matching `query` (case-insensitive).
///
/// Searches across text, Flex plain text/alt text, file names, location titles/addresses,
/// and shared contact names/MIDs.
pub fn find_in_chat_matches(messages: &[ChatMessage], query: &str) -> Vec<usize> {
    let needle = query.trim().to_lowercase();
    if needle.is_empty() {
        return Vec::new();
    }

    messages
        .iter()
        .enumerate()
        .filter_map(|(idx, msg)| {
            let matched = match &msg.content {
                MessageContent::Text(txt) => txt.to_lowercase().contains(&needle),
                MessageContent::Flex {
                    alt_text,
                    flex_json,
                } => {
                    alt_text.to_lowercase().contains(&needle)
                        || extract_flex_plain_text(alt_text, flex_json)
                            .to_lowercase()
                            .contains(&needle)
                }
                MessageContent::File { file_name, .. } => {
                    file_name.to_lowercase().contains(&needle)
                }
                MessageContent::Location { title, address, .. } => {
                    title.to_lowercase().contains(&needle)
                        || address.to_lowercase().contains(&needle)
                }
                MessageContent::Contact { display_name, mid } => {
                    display_name.to_lowercase().contains(&needle)
                        || mid.to_lowercase().contains(&needle)
                }
                _ => false,
            };
            matched.then_some(idx)
        })
        .collect()
}

/// Render the central chat panel: header, optional in-chat search bar, collapsible info drawer,
/// docked composer/staging/emoji/stickers, and modern timeline with floating scroll-to-bottom FAB.
#[allow(clippy::too_many_arguments)]
pub fn render_chat_view(
    ui: &mut Ui,
    selected_chat: Option<&ChatSummary>,
    messages: &[ChatMessage],
    chat_density: ChatDensity,
    is_pinned: bool,
    show_back_button: bool,
    view_state: &mut ChatViewState,
    sticker_packs: &[StickerPack],
    selected_sticker_pack: &mut usize,
    sticker_paths: &HashMap<String, PathBuf>,
    prefetched_stickers: &mut HashSet<String>,
    palette: &LinePalette,
    emoji_cache: &mut ColorEmojiCache,
    draft: &mut String,
    staged_attachment: &mut Option<StagedAttachment>,
    sticker_picker_open: &mut bool,
    preview_image: &mut ImagePreviewState,
    images_dir: &Path,
    force_scroll_bottom: bool,
    file_picker_tx: &Sender<(String, StagedAttachment)>,
    on_cmd: &mut dyn FnMut(UiCommand),
    on_toast: &mut dyn FnMut(String, ToastKind),
) -> Option<ChatViewAction> {
    let panel_rect = ui.max_rect();

    let Some(chat) = selected_chat else {
        Frame::new().fill(palette.chat_bg).show(ui, |ui| {
            ui.set_min_size(ui.available_size());
            let pad = ((ui.available_height() - 80.0) * 0.44).max(24.0);
            ui.add_space(pad);
            ui.vertical_centered(|ui| {
                ui.label(
                    RichText::new("เลือกห้องแชททางซ้าย หรือกด Ctrl+K เพื่อเปิดแท็บแชท")
                        .strong()
                        .color(palette.primary_text),
                );
                ui.add_space(6.0);
                ui.label(
                    RichText::new(
                        "Ctrl+Tab สลับแท็บ  •  Ctrl+W ปิดแท็บ  •  Alt+↑/↓ เปลี่ยนห้อง  •  Ctrl+F ค้นหาข้อความ  •  Ctrl+Shift+S แคปหน้าจอ",
                    )
                    .small()
                    .color(palette.muted_text),
                );
            });
        });
        return None;
    };

    let mut action: Option<ChatViewAction> = None;

    // Handle dropped files onto the active chat window (supports both images and any general file)
    let dropped_files = ui.ctx().input(|i| i.raw.dropped_files.clone());
    if !dropped_files.is_empty() {
        if let Some(path) = dropped_files.iter().filter_map(|f| f.path.as_ref()).next() {
            *staged_attachment = Some(StagedAttachment::from_path(path.clone()));
        } else {
            on_toast(
                "ไม่สามารถอ่านพาธไฟล์ที่ลากวางได้".to_string(),
                ToastKind::Error,
            );
        }
    }

    let focus_in_chat_search_key = Id::new(("focus_in_chat_search", &chat.chat_mid));

    // 1. Modern 64px Header Bar pinned to top of central panel
    TopBottomPanel::top("chat_view_header")
        .exact_height(64.0)
        .frame(
            Frame::new()
                .fill(palette.surface_bg)
                .inner_margin(Margin::symmetric(16, 0)),
        )
        .show_inside(ui, |ui| {
            let header_rect = ui.max_rect().expand2(vec2(16.0, 0.0));
            ui.horizontal_centered(|ui| {
                ui.set_height(64.0);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;

                    // More menu (MoreVertical)
                    let more_popup_id = ui.make_persistent_id(("chat_header_more", &chat.chat_mid));
                    let more_open = ui.memory(|m| m.is_popup_open(more_popup_id));
                    let more_resp = icons::icon_button(
                        ui,
                        IconKind::MoreVertical,
                        34.0,
                        18.0,
                        "ตัวเลือกเพิ่มเติม",
                        more_open,
                        palette,
                    );
                    if more_resp.clicked() {
                        ui.memory_mut(|m| m.toggle_popup(more_popup_id));
                    }

                    egui::popup::popup_below_widget(
                        ui,
                        more_popup_id,
                        &more_resp,
                        PopupCloseBehavior::CloseOnClickOutside,
                        |ui| {
                            ui.set_min_width(180.0);
                            ui.spacing_mut().item_spacing.y = 4.0;

                            if ui
                                .add_sized(
                                    [ui.available_width(), 28.0],
                                    Button::new(
                                        RichText::new("รีเฟรชข้อความ").color(palette.primary_text),
                                    )
                                    .fill(Color32::TRANSPARENT)
                                    .stroke(Stroke::NONE),
                                )
                                .clicked()
                            {
                                on_cmd(UiCommand::SelectChat {
                                    chat_mid: chat.chat_mid.clone(),
                                });
                                ui.memory_mut(|m| m.close_popup());
                            }

                            let pin_label = if is_pinned {
                                "เลิกปักหมุดแท็บ"
                            } else {
                                "ปักหมุดแท็บ"
                            };
                            if ui
                                .add_sized(
                                    [ui.available_width(), 28.0],
                                    Button::new(
                                        RichText::new(pin_label).color(palette.primary_text),
                                    )
                                    .fill(Color32::TRANSPARENT)
                                    .stroke(Stroke::NONE),
                                )
                                .clicked()
                            {
                                action = Some(ChatViewAction::Tab(TabBarAction::TogglePin(
                                    chat.chat_mid.clone(),
                                )));
                                ui.memory_mut(|m| m.close_popup());
                            }

                            ui.separator();

                            if ui
                                .add_sized(
                                    [ui.available_width(), 28.0],
                                    Button::new(
                                        RichText::new("ปิดแท็บนี้").color(palette.error_text),
                                    )
                                    .fill(Color32::TRANSPARENT)
                                    .stroke(Stroke::NONE),
                                )
                                .clicked()
                            {
                                action = Some(ChatViewAction::Tab(TabBarAction::Close(
                                    chat.chat_mid.clone(),
                                )));
                                ui.memory_mut(|m| m.close_popup());
                            }
                        },
                    );

                    // Info button
                    if icons::icon_button(
                        ui,
                        IconKind::Info,
                        34.0,
                        18.0,
                        "ข้อมูลห้องแชท",
                        view_state.info_panel_open,
                        palette,
                    )
                    .clicked()
                    {
                        view_state.info_panel_open = !view_state.info_panel_open;
                    }

                    // In-chat Search button
                    if icons::icon_button(
                        ui,
                        IconKind::Search,
                        34.0,
                        18.0,
                        "ค้นหาในห้องแชท",
                        view_state.in_chat_search_open,
                        palette,
                    )
                    .clicked()
                    {
                        view_state.in_chat_search_open = !view_state.in_chat_search_open;
                        if view_state.in_chat_search_open {
                            ui.ctx()
                                .data_mut(|d| d.insert_temp(focus_in_chat_search_key, true));
                        }
                    }

                    // Left side: optional Back button + 40px avatar + Name/Subtitle stack
                    ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 10.0;

                        if show_back_button
                            && icons::icon_button(
                                ui,
                                IconKind::ChevronLeft,
                                34.0,
                                18.0,
                                "กลับไปรายชื่อแชท",
                                false,
                                palette,
                            )
                            .clicked()
                        {
                            action = Some(ChatViewAction::BackToList);
                        }

                        icons::render_avatar(
                            ui,
                            chat.avatar_local_path.as_deref(),
                            &chat.chat_mid,
                            &chat.name,
                            40.0,
                        );

                        let type_label = match chat.chat_type {
                            ChatType::User => "แชทส่วนตัว",
                            ChatType::Group => "กลุ่ม",
                            ChatType::Room => "ห้องแชท",
                        };
                        let subtitle = if chat.is_e2ee_enabled {
                            format!("{type_label}  •  เข้ารหัส E2EE")
                        } else {
                            type_label.to_string()
                        };

                        ui.vertical(|ui| {
                            ui.add_space(11.0);
                            ui.spacing_mut().item_spacing.y = 2.0;
                            ui.add(
                                Label::new(
                                    RichText::new(&chat.name)
                                        .strong()
                                        .size(16.5)
                                        .color(palette.primary_text),
                                )
                                .truncate(),
                            );
                            ui.add(
                                Label::new(
                                    RichText::new(subtitle)
                                        .size(12.0)
                                        .color(palette.muted_text),
                                )
                                .truncate(),
                            );
                        });
                    });
                });
            });

            ui.painter().hline(
                header_rect.x_range(),
                header_rect.max.y - 0.5,
                Stroke::new(1.0_f32, palette.border),
            );
        });

    // 1b. Collapsible In-Conversation Search Bar
    let mut search_match_set: HashSet<usize> = HashSet::new();
    let mut focused_match_msg_idx: Option<usize> = None;
    let mut scroll_to_match_idx: Option<usize> = None;

    if view_state.in_chat_search_open {
        let prev_query = view_state.in_chat_search_query.clone();
        let mut search_matches = find_in_chat_matches(messages, &view_state.in_chat_search_query);
        if search_matches.is_empty() {
            view_state.in_chat_search_match_idx = 0;
        } else if view_state.in_chat_search_match_idx >= search_matches.len() {
            view_state.in_chat_search_match_idx = search_matches.len() - 1;
        }

        let mut close_search = false;
        let mut step_delta: isize = 0;

        TopBottomPanel::top("chat_in_chat_search_bar")
            .exact_height(46.0)
            .frame(
                Frame::new()
                    .fill(palette.sidebar_bg)
                    .inner_margin(Margin::symmetric(14, 0)),
            )
            .show_inside(ui, |ui| {
                let bar_rect = ui.max_rect().expand2(vec2(14.0, 0.0));
                let input_id = Id::new(("in_chat_search_input", &chat.chat_mid));
                let is_focused = ui.memory(|m| m.has_focus(input_id));

                ui.horizontal_centered(|ui| {
                    ui.set_height(46.0);
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;

                        if icons::icon_button(
                            ui,
                            IconKind::Close,
                            28.0,
                            14.0,
                            "ปิดการค้นหาในห้องแชท",
                            false,
                            palette,
                        )
                        .clicked()
                        {
                            close_search = true;
                        }

                        let has_matches = !search_matches.is_empty();
                        if render_search_nav_button(ui, false, has_matches, "ผลลัพธ์ถัดไป", palette)
                            .clicked()
                        {
                            step_delta = 1;
                        }
                        if render_search_nav_button(ui, true, has_matches, "ผลลัพธ์ก่อนหน้า", palette)
                            .clicked()
                        {
                            step_delta = -1;
                        }

                        if !view_state.in_chat_search_query.trim().is_empty() {
                            let (counter_text, counter_color) = if search_matches.is_empty() {
                                ("ไม่พบ".to_string(), palette.error_text)
                            } else {
                                (
                                    format!(
                                        "{} / {}",
                                        view_state.in_chat_search_match_idx + 1,
                                        search_matches.len()
                                    ),
                                    palette.muted_text,
                                )
                            };
                            ui.add_space(4.0);
                            ui.label(
                                RichText::new(counter_text)
                                    .size(12.0)
                                    .strong()
                                    .color(counter_color),
                            );
                            ui.add_space(4.0);
                        }

                        ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                            let capsule_w = ui.available_width().max(120.0);
                            Frame::new()
                                .fill(palette.surface_bg)
                                .corner_radius(CornerRadius::same(10))
                                .stroke(if is_focused {
                                    Stroke::new(1.5_f32, palette.accent)
                                } else {
                                    Stroke::new(1.0_f32, palette.border)
                                })
                                .inner_margin(Margin::symmetric(8, 0))
                                .show(ui, |ui| {
                                    ui.set_width((capsule_w - 16.0).max(100.0));
                                    ui.set_height(32.0);
                                    ui.horizontal_centered(|ui| {
                                        ui.set_height(32.0);
                                        ui.spacing_mut().item_spacing.x = 6.0;
                                        let (icon_rect, _) = ui.allocate_exact_size(
                                            vec2(14.0, 14.0),
                                            Sense::hover(),
                                        );
                                        icons::paint_icon(
                                            ui.painter(),
                                            icon_rect,
                                            IconKind::Search,
                                            if is_focused {
                                                palette.accent
                                            } else {
                                                palette.muted_text
                                            },
                                            1.5,
                                        );

                                        let input_w = (ui.available_width() - 4.0).max(60.0);
                                        let resp = ui.add(
                                            TextEdit::singleline(
                                                &mut view_state.in_chat_search_query,
                                            )
                                            .id(input_id)
                                            .frame(false)
                                            .desired_width(input_w)
                                            .hint_text("ค้นหาในห้องแชท..."),
                                        );

                                        let want_focus: bool = ui
                                            .ctx()
                                            .data_mut(|d| {
                                                d.remove_temp(focus_in_chat_search_key)
                                            })
                                            .unwrap_or(false);
                                        if want_focus {
                                            resp.request_focus();
                                        }

                                        if resp.has_focus()
                                            && ui.input(|i| i.key_pressed(Key::Enter))
                                        {
                                            let shift = ui.input(|i| i.modifiers.shift);
                                            step_delta = if shift { -1 } else { 1 };
                                        }
                                    });
                                });
                        });
                    });
                });

                ui.painter().hline(
                    bar_rect.x_range(),
                    bar_rect.max.y - 0.5,
                    Stroke::new(1.0_f32, palette.border),
                );
            });

        if close_search {
            view_state.in_chat_search_open = false;
            view_state.in_chat_search_query.clear();
            view_state.in_chat_search_match_idx = 0;
            search_matches.clear();
        } else {
            if view_state.in_chat_search_query != prev_query {
                search_matches = find_in_chat_matches(messages, &view_state.in_chat_search_query);
                if search_matches.is_empty() {
                    view_state.in_chat_search_match_idx = 0;
                } else {
                    view_state.in_chat_search_match_idx = search_matches.len() - 1;
                    scroll_to_match_idx =
                        search_matches.get(view_state.in_chat_search_match_idx).copied();
                }
            } else if step_delta != 0 && !search_matches.is_empty() {
                let len = search_matches.len() as isize;
                let next = (view_state.in_chat_search_match_idx as isize + step_delta)
                    .rem_euclid(len) as usize;
                view_state.in_chat_search_match_idx = next;
                scroll_to_match_idx = search_matches.get(next).copied();
            }

            if !search_matches.is_empty() {
                search_match_set.extend(search_matches.iter().copied());
                focused_match_msg_idx =
                    search_matches.get(view_state.in_chat_search_match_idx).copied();
            }
        }
    }

    // 1c. Collapsible Conversation Info Panel (right side drawer when width >= 520px)
    if view_state.info_panel_open && ui.available_width() >= 520.0 {
        if let Some(info_action) = render_info_panel(
            ui,
            chat,
            messages,
            is_pinned,
            &mut view_state.info_panel_open,
            preview_image,
            palette,
        ) {
            action = Some(info_action);
        }
    }

    // 2a. Modern Message Composer pinned at very bottom
    let editor_id = Id::new(("chat_composer_input", &chat.chat_mid));
    let editor_focused = ui.memory(|m| m.has_focus(editor_id));
    let capsule_stroke = if editor_focused {
        Stroke::new(1.5_f32, palette.accent)
    } else {
        Stroke::new(1.0_f32, palette.border)
    };

    let composer_inner_w =
        (ui.available_width() - f32::from(COMPOSER_PANEL_PAD_X) * 2.0).max(320.0);
    let capsule_outer_w =
        (composer_inner_w - COMPOSER_TOOLBAR_W - COMPOSER_SEND_BTN_D - COMPOSER_ROW_GAP * 2.0)
            .max(120.0);
    let capsule_frame_pad_x =
        f32::from(COMPOSER_CAPSULE_PAD_X) * 2.0 + capsule_stroke.width * 2.0;
    let capsule_frame_pad_y =
        f32::from(COMPOSER_CAPSULE_PAD_Y) * 2.0 + capsule_stroke.width * 2.0;
    let capsule_inner_w = (capsule_outer_w - capsule_frame_pad_x).max(80.0);

    let body_font = egui::TextStyle::Body.resolve(ui.style());
    let row_height = ui.fonts(|f| f.row_height(&body_font));
    let wrap_width = (capsule_inner_w - COMPOSER_TEXT_MARGIN.sum().x).max(24.0);
    let text_h = if draft.is_empty() {
        row_height
    } else {
        ui.fonts(|f| {
            f.layout_job(egui::text::LayoutJob::simple(
                draft.to_owned(),
                body_font,
                Color32::WHITE,
                wrap_width,
            ))
        })
        .size()
        .y
        .max(row_height)
    };
    let scroll_h = (text_h + COMPOSER_TEXT_MARGIN.sum().y)
        .clamp(COMPOSER_MIN_SCROLL_H, COMPOSER_MAX_SCROLL_H);
    let capsule_outer_h = scroll_h + capsule_frame_pad_y;
    let row_h = capsule_outer_h.max(COMPOSER_MIN_ROW_H);
    let panel_h = row_h + f32::from(COMPOSER_PANEL_PAD_Y) * 2.0;

    TopBottomPanel::bottom("chat_view_composer")
        .exact_height(panel_h)
        .frame(
            Frame::new()
                .fill(palette.surface_bg)
                .inner_margin(Margin::symmetric(
                    COMPOSER_PANEL_PAD_X,
                    COMPOSER_PANEL_PAD_Y,
                )),
        )
        .show_inside(ui, |ui| {
            let composer_rect = ui.max_rect().expand2(vec2(
                f32::from(COMPOSER_PANEL_PAD_X),
                f32::from(COMPOSER_PANEL_PAD_Y),
            ));
            ui.painter().hline(
                composer_rect.x_range(),
                composer_rect.min.y + 0.5,
                Stroke::new(1.0_f32, palette.border),
            );

            let can_enter_send_staged = staged_attachment.is_some()
                && draft.trim().is_empty()
                && !ui.ctx().wants_keyboard_input();

            // Non-blocking clipboard image paste (Ctrl+V when clipboard has no text payload).
            let paste_image_triggered = editor_focused
                && ui.input(|i| {
                    let ctrl_v = i.modifiers.command && i.key_pressed(Key::V);
                    let has_text_paste = i
                        .events
                        .iter()
                        .any(|ev| matches!(ev, egui::Event::Paste(text) if !text.is_empty()));
                    ctrl_v && !has_text_paste
                });
            if paste_image_triggered {
                spawn_clipboard_image_paste(
                    chat.chat_mid.clone(),
                    images_dir.to_path_buf(),
                    file_picker_tx.clone(),
                    ui.ctx().clone(),
                );
            }

            // Consume plain Enter before TextEdit processes it so Enter sends without inserting '\n'.
            let send_via_enter = (editor_focused || can_enter_send_staged)
                && ui.input_mut(|i| {
                    !i.modifiers.shift && i.consume_key(Modifiers::NONE, Key::Enter)
                });

            let mut trigger_send = send_via_enter;

            ui.allocate_ui_with_layout(
                vec2(ui.available_width(), row_h),
                Layout::left_to_right(Align::BOTTOM),
                |ui| {
                    ui.spacing_mut().item_spacing.x = COMPOSER_ROW_GAP;

                    // Left horizontal outline icon toolbar (5 x 34x34 icons, spacing 4px)
                    ui.allocate_ui_with_layout(
                        vec2(COMPOSER_TOOLBAR_W, COMPOSER_MIN_ROW_H),
                        Layout::left_to_right(Align::Center),
                        |ui| {
                            ui.spacing_mut().item_spacing.x = 4.0;

                            // Paperclip: non-blocking general file dialog
                            if icons::icon_button(
                                ui,
                                IconKind::Paperclip,
                                34.0,
                                18.0,
                                "แนบไฟล์",
                                false,
                                palette,
                            )
                            .clicked()
                            {
                                let tx = file_picker_tx.clone();
                                let chat_mid = chat.chat_mid.clone();
                                let ctx = ui.ctx().clone();
                                std::thread::spawn(move || {
                                    if let Some(path) = rfd::FileDialog::new().pick_file() {
                                        let _ = tx.send((chat_mid, StagedAttachment::File(path)));
                                        ctx.request_repaint();
                                    }
                                });
                            }

                            // Image: non-blocking image file dialog
                            if icons::icon_button(
                                ui,
                                IconKind::Image,
                                34.0,
                                18.0,
                                "ส่งรูปภาพ",
                                false,
                                palette,
                            )
                            .clicked()
                            {
                                let tx = file_picker_tx.clone();
                                let chat_mid = chat.chat_mid.clone();
                                let ctx = ui.ctx().clone();
                                std::thread::spawn(move || {
                                    if let Some(path) = rfd::FileDialog::new()
                                        .add_filter("Images", &["png", "jpg", "jpeg", "webp"])
                                        .pick_file()
                                    {
                                        let _ =
                                            tx.send((chat_mid, StagedAttachment::from_path(path)));
                                        ctx.request_repaint();
                                    }
                                });
                            }

                            // Screenshot
                            if icons::icon_button(
                                ui,
                                IconKind::Screenshot,
                                34.0,
                                18.0,
                                "จับภาพหน้าจอ (Ctrl+Shift+S)",
                                false,
                                palette,
                            )
                            .clicked()
                            {
                                on_cmd(UiCommand::CaptureScreenshot {
                                    chat_mid: chat.chat_mid.clone(),
                                });
                            }

                            // Emoji picker toggle (mutually exclusive with sticker picker)
                            if icons::icon_button(
                                ui,
                                IconKind::Smile,
                                34.0,
                                18.0,
                                "อีโมจิ",
                                view_state.emoji_picker_open,
                                palette,
                            )
                            .clicked()
                            {
                                view_state.emoji_picker_open = !view_state.emoji_picker_open;
                                if view_state.emoji_picker_open {
                                    *sticker_picker_open = false;
                                }
                            }

                            // Sticker picker toggle (mutually exclusive with emoji picker)
                            if icons::icon_button(
                                ui,
                                IconKind::Sticker,
                                34.0,
                                18.0,
                                "สติกเกอร์",
                                *sticker_picker_open,
                                palette,
                            )
                            .clicked()
                            {
                                *sticker_picker_open = !*sticker_picker_open;
                                if *sticker_picker_open {
                                    view_state.emoji_picker_open = false;
                                }
                            }
                        },
                    );

                    // Center rounded input capsule (min height 44px, grows up to ~160px)
                    let capsule_resp = Frame::new()
                        .fill(palette.surface_subtle)
                        .corner_radius(CornerRadius::same(16))
                        .stroke(capsule_stroke)
                        .inner_margin(Margin::symmetric(
                            COMPOSER_CAPSULE_PAD_X,
                            COMPOSER_CAPSULE_PAD_Y,
                        ))
                        .show(ui, |ui| {
                            ui.allocate_ui_with_layout(
                                vec2(capsule_inner_w, scroll_h),
                                Layout::top_down(Align::LEFT),
                                |ui| {
                                    ScrollArea::vertical()
                                        .id_salt(("composer_input_scroll", &chat.chat_mid))
                                        .min_scrolled_height(scroll_h)
                                        .max_height(scroll_h)
                                        .auto_shrink([false, false])
                                        .show(ui, |ui| {
                                            ui.add(
                                                TextEdit::multiline(draft)
                                                    .id(editor_id)
                                                    .frame(false)
                                                    .margin(COMPOSER_TEXT_MARGIN)
                                                    .desired_rows(1)
                                                    .desired_width(f32::INFINITY)
                                                    .min_size(vec2(capsule_inner_w, scroll_h))
                                                    .text_color(palette.composer_text)
                                                    .hint_text(
                                                        RichText::new(
                                                            "พิมพ์ข้อความ... (Enter ส่ง, Shift+Enter ขึ้นบรรทัดใหม่)",
                                                        )
                                                        .color(palette.composer_placeholder),
                                                    ),
                                            )
                                        })
                                        .inner
                                },
                            )
                            .inner
                        });

                    let editor_resp = capsule_resp.inner;
                    let capsule_rect = capsule_resp.response.rect;
                    if editor_resp.changed() {
                        ui.ctx().request_repaint();
                    }
                    if !editor_resp.clicked()
                        && ui.input(|i| {
                            i.pointer.primary_clicked()
                                && i.pointer
                                    .interact_pos()
                                    .is_some_and(|pos| capsule_rect.contains(pos))
                        })
                    {
                        ui.memory_mut(|m| m.request_focus(editor_id));
                    }

                    // Right circular Paper Plane Send Button (42x42)
                    let can_send = !draft.trim().is_empty() || staged_attachment.is_some();
                    let (send_fill, send_hover, send_icon_color) = if can_send {
                        (palette.accent, palette.accent_hover, palette.on_accent)
                    } else {
                        (
                            palette.surface_subtle,
                            palette.surface_subtle,
                            palette.muted_text,
                        )
                    };

                    ui.allocate_ui_with_layout(
                        vec2(COMPOSER_SEND_BTN_D, COMPOSER_MIN_ROW_H),
                        Layout::left_to_right(Align::Center),
                        |ui| {
                            if icons::circle_icon_button(
                                ui,
                                IconKind::Send,
                                COMPOSER_SEND_BTN_D,
                                18.0,
                                send_fill,
                                send_hover,
                                send_icon_color,
                                can_send,
                                "ส่งข้อความ (Enter)",
                            )
                            .clicked()
                            {
                                trigger_send = true;
                            }
                        },
                    );
                },
            );

            // Atomic send guard
            if trigger_send && (!draft.trim().is_empty() || staged_attachment.is_some()) {
                let text = draft.trim().to_string();
                if !text.is_empty() {
                    draft.clear();
                    if let Some(mut state) =
                        egui::widgets::text_edit::TextEditState::load(ui.ctx(), editor_id)
                    {
                        state
                            .cursor
                            .set_char_range(Some(egui::text::CCursorRange::one(
                                egui::text::CCursor::new(0),
                            )));
                        state.store(ui.ctx(), editor_id);
                    }
                    on_cmd(UiCommand::SendText {
                        chat_mid: chat.chat_mid.clone(),
                        text,
                    });
                }
                if let Some(att) = staged_attachment.take() {
                    match att {
                        StagedAttachment::Image(file_path) => {
                            on_cmd(UiCommand::SendImage {
                                chat_mid: chat.chat_mid.clone(),
                                file_path,
                            });
                        }
                        StagedAttachment::File(file_path) => {
                            on_cmd(UiCommand::SendFile {
                                chat_mid: chat.chat_mid.clone(),
                                file_path,
                            });
                        }
                    }
                }
            }
        });

    // 2b. Staged Attachment Strip directly above the composer
    if let Some(staged) = staged_attachment.clone() {
        let mut send_staged = false;
        let mut cancel_staged = false;
        let is_image = matches!(staged, StagedAttachment::Image(_));
        let staged_path = staged.path().to_path_buf();

        TopBottomPanel::bottom("chat_staged_attachment_bar")
            .frame(
                Frame::new()
                    .fill(palette.surface_subtle)
                    .inner_margin(Margin::symmetric(12, 8))
                    .stroke(Stroke::new(1.0_f32, palette.border)),
            )
            .show_inside(ui, |ui| {
                ui.horizontal(|ui| {
                    if is_image {
                        ui.add(
                            Image::new(file_uri(&staged_path))
                                .fit_to_exact_size(vec2(52.0, 52.0))
                                .corner_radius(CornerRadius::same(8)),
                        );
                    } else {
                        let ext_badge = staged_path
                            .extension()
                            .and_then(|e| e.to_str())
                            .filter(|s| !s.is_empty())
                            .map(|s| s.chars().take(4).collect::<String>().to_ascii_uppercase())
                            .unwrap_or_else(|| "FILE".to_string());
                        Frame::new()
                            .fill(palette.card_bg)
                            .stroke(Stroke::new(1.0_f32, palette.border))
                            .corner_radius(CornerRadius::same(8))
                            .show(ui, |ui| {
                                let (badge_rect, _) =
                                    ui.allocate_exact_size(vec2(52.0, 52.0), Sense::hover());
                                ui.painter().text(
                                    badge_rect.center(),
                                    Align2::CENTER_CENTER,
                                    ext_badge,
                                    FontId::proportional(13.0),
                                    palette.accent,
                                );
                            });
                    }

                    ui.add_space(8.0);

                    let file_name = staged_path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or(if is_image { "image" } else { "file" });

                    let subtitle = if is_image {
                        "พร้อมส่งรูปภาพ — กด Enter หรือคลิก \"ส่งรูป\"".to_string()
                    } else {
                        let size_prefix = std::fs::metadata(&staged_path)
                            .map(|m| format!("{}  •  ", format_file_size(m.len())))
                            .unwrap_or_default();
                        format!("{size_prefix}พร้อมส่งไฟล์ — กด Enter หรือคลิก \"ส่งไฟล์\"")
                    };

                    let action_label = if is_image { "ส่งรูป" } else { "ส่งไฟล์" };

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.button("ยกเลิก").clicked() {
                            cancel_staged = true;
                        }
                        let send_att_btn = Button::new(
                            RichText::new(action_label)
                                .strong()
                                .color(palette.on_accent),
                        )
                        .fill(palette.accent);
                        if ui.add(send_att_btn).clicked() {
                            send_staged = true;
                        }

                        ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                            ui.vertical(|ui| {
                                ui.add(
                                    Label::new(
                                        RichText::new(file_name)
                                            .strong()
                                            .color(palette.primary_text),
                                    )
                                    .truncate(),
                                );
                                ui.label(
                                    RichText::new(subtitle)
                                        .small()
                                        .color(palette.muted_text),
                                );
                            });
                        });
                    });
                });
            });

        if send_staged {
            *staged_attachment = None;
            match staged {
                StagedAttachment::Image(file_path) => {
                    on_cmd(UiCommand::SendImage {
                        chat_mid: chat.chat_mid.clone(),
                        file_path,
                    });
                }
                StagedAttachment::File(file_path) => {
                    on_cmd(UiCommand::SendFile {
                        chat_mid: chat.chat_mid.clone(),
                        file_path,
                    });
                }
            }
        } else if cancel_staged {
            *staged_attachment = None;
        }
    }

    // 2c. Docked Emoji Quick Picker stacked above staged strip / composer
    if view_state.emoji_picker_open {
        render_emoji_picker_drawer(
            ui,
            &chat.chat_mid,
            editor_id,
            view_state,
            draft,
            emoji_cache,
            palette,
        );
    }

    // 2d. Docked Sticker Drawer stacked above staged strip / composer
    sticker_picker::render_sticker_drawer(
        ui,
        sticker_picker_open,
        &chat.chat_mid,
        sticker_packs,
        selected_sticker_pack,
        sticker_paths,
        prefetched_stickers,
        palette,
        on_cmd,
    );

    // 3. Smart Scrollable Message Timeline fills remaining space
    let mut timeline_rect = Rect::NOTHING;
    CentralPanel::default()
        .frame(
            Frame::new()
                .fill(palette.chat_bg)
                .inner_margin(Margin::symmetric(16, 12)),
        )
        .show_inside(ui, |ui| {
            timeline_rect = ui.max_rect();
            let stick_bottom = (!view_state.is_scrolled_up
                || force_scroll_bottom
                || view_state.jump_to_bottom_requested)
                && scroll_to_match_idx.is_none();

            let scroll_out = ScrollArea::vertical()
                .id_salt(("chat_timeline", &chat.chat_mid))
                .stick_to_bottom(stick_bottom)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    if messages.is_empty() {
                        ui.add_space(40.0);
                        ui.vertical_centered(|ui| {
                            ui.label(
                                RichText::new("ยังไม่มีข้อความในห้องแชทนี้")
                                    .color(palette.muted_text),
                            );
                        });
                        return;
                    }

                    // Inline Load Older pill at top of message history
                    if let Some(oldest) = messages.first() {
                        ui.vertical_centered(|ui| {
                            let load_btn = Button::new(
                                RichText::new("โหลดข้อความเก่ากว่านี้")
                                    .small()
                                    .color(palette.muted_text),
                            )
                            .fill(palette.surface_subtle)
                            .stroke(Stroke::new(1.0_f32, palette.border))
                            .corner_radius(CornerRadius::same(14));

                            if ui.add(load_btn).clicked() {
                                on_cmd(UiCommand::LoadOlderMessages {
                                    chat_mid: chat.chat_mid.clone(),
                                    before_ts: oldest.created_at,
                                });
                            }
                        });
                        ui.add_space(10.0);
                    }

                    let show_sender_names = chat.chat_type != ChatType::User;
                    let max_bubble_w = (ui.available_width() * 0.68).clamp(200.0, 580.0);
                    let today = Local::now().date_naive();
                    let (burst_gap, change_gap) = match chat_density {
                        ChatDensity::Comfortable => (4.0, 14.0),
                        ChatDensity::Compact => (3.0, 10.0),
                    };

                    for (idx, msg) in messages.iter().enumerate() {
                        let prev = if idx > 0 { Some(&messages[idx - 1]) } else { None };
                        let next = messages.get(idx + 1);

                        let show_date_divider = match prev {
                            None => true,
                            Some(p) => local_date_of(p.created_at) != local_date_of(msg.created_at),
                        };

                        if show_date_divider {
                            let divider_label = format_date_divider(msg.created_at, today);
                            if !divider_label.is_empty() {
                                if idx > 0 {
                                    ui.add_space(6.0);
                                }
                                ui.vertical_centered(|ui| {
                                    Frame::new()
                                        .fill(palette.date_pill_bg)
                                        .corner_radius(CornerRadius::same(12))
                                        .inner_margin(Margin::symmetric(12, 4))
                                        .show(ui, |ui| {
                                            ui.label(
                                                RichText::new(divider_label)
                                                    .small()
                                                    .color(palette.muted_text),
                                            );
                                        });
                                });
                                ui.add_space(10.0);
                            }
                        }

                        let grouped_with_prev =
                            prev.is_some_and(|p| should_group_with_previous(p, msg));
                        let grouped_with_next =
                            next.is_some_and(|n| should_group_with_previous(msg, n));

                        let is_media = matches!(
                            msg.content,
                            MessageContent::Image { .. }
                                | MessageContent::Sticker { .. }
                                | MessageContent::Video { .. }
                                | MessageContent::Audio { .. }
                                | MessageContent::File { .. }
                                | MessageContent::Location { .. }
                                | MessageContent::Flex { .. }
                                | MessageContent::Call { .. }
                                | MessageContent::Contact { .. }
                        );
                        let show_sender =
                            show_sender_names && !msg.is_outgoing && !grouped_with_prev;
                        let show_meta = !grouped_with_next || is_media;
                        let is_search_match = search_match_set.contains(&idx);
                        let is_focused_match = focused_match_msg_idx == Some(idx);

                        let row_rect = render_message_row(
                            ui,
                            msg,
                            chat_density,
                            grouped_with_next,
                            show_sender,
                            show_meta,
                            is_search_match,
                            is_focused_match,
                            max_bubble_w,
                            sticker_paths,
                            palette,
                            emoji_cache,
                            preview_image,
                            on_cmd,
                            on_toast,
                        );

                        if scroll_to_match_idx == Some(idx) {
                            ui.scroll_to_rect(row_rect, Some(Align::Center));
                        }

                        if grouped_with_next {
                            ui.add_space(burst_gap);
                        } else {
                            ui.add_space(change_gap);
                        }
                    }

                    if (force_scroll_bottom || view_state.jump_to_bottom_requested)
                        && scroll_to_match_idx.is_none()
                    {
                        let (anchor_rect, _) =
                            ui.allocate_exact_size(vec2(1.0, 1.0), Sense::hover());
                        ui.scroll_to_rect(anchor_rect, Some(Align::BOTTOM));
                    }
                });

            let max_offset = (scroll_out.content_size.y - scroll_out.inner_rect.height()).max(0.0);
            let distance_from_bottom = (max_offset - scroll_out.state.offset.y).max(0.0);
            if view_state.jump_to_bottom_requested || force_scroll_bottom {
                if distance_from_bottom <= 110.0 || max_offset <= 40.0 {
                    view_state.is_scrolled_up = false;
                    view_state.unread_while_scrolled_up = 0;
                    view_state.jump_to_bottom_requested = false;
                } else {
                    ui.ctx().request_repaint();
                }
            } else {
                view_state.record_scroll_position(max_offset, scroll_out.state.offset.y);
            }
        });

    // 3b. Floating Scroll-to-Bottom Button (FAB)
    if view_state.is_scrolled_up && timeline_rect.is_positive() {
        render_scroll_to_bottom_fab(ui.ctx(), &chat.chat_mid, timeline_rect, view_state, palette);
    }

    // Full-panel drag-hover overlay when dragging files over the window
    let is_hovering_files = ui.ctx().input(|i| !i.raw.hovered_files.is_empty());
    if is_hovering_files {
        let painter = ui.ctx().layer_painter(LayerId::new(
            Order::Foreground,
            Id::new("chat_drop_overlay"),
        ));
        let overlay_rect = panel_rect.shrink(6.0);
        painter.rect(
            overlay_rect,
            CornerRadius::same(12),
            palette.drop_overlay_bg,
            Stroke::new(2.0_f32, palette.accent),
            egui::StrokeKind::Inside,
        );

        let message = format!(
            "ปล่อยไฟล์หรือรูปภาพที่นี่เพื่อเตรียมส่งไปยัง {}",
            chat.name
        );
        let galley = painter.layout_no_wrap(
            message,
            FontId::proportional(16.0),
            palette.primary_text,
        );
        let pill_size = galley.size() + vec2(32.0, 20.0);
        let pill_rect = Rect::from_center_size(overlay_rect.center(), pill_size);
        painter.rect(
            pill_rect,
            CornerRadius::same(12),
            palette.card_bg,
            Stroke::new(1.5_f32, palette.accent),
            egui::StrokeKind::Inside,
        );
        painter.galley(
            pill_rect.center() - galley.size() * 0.5,
            galley,
            palette.primary_text,
        );
    }

    action
}

fn spawn_clipboard_image_paste(
    chat_mid: String,
    images_dir: PathBuf,
    tx: Sender<(String, StagedAttachment)>,
    ctx: Context,
) {
    std::thread::spawn(move || {
        let png_bytes = Command::new("wl-paste")
            .args(["--no-newline", "--type", "image/png"])
            .output()
            .ok()
            .filter(|out| out.status.success() && is_valid_png_bytes(&out.stdout))
            .map(|out| out.stdout)
            .or_else(|| {
                Command::new("xclip")
                    .args(["-selection", "clipboard", "-t", "image/png", "-o"])
                    .output()
                    .ok()
                    .filter(|out| out.status.success() && is_valid_png_bytes(&out.stdout))
                    .map(|out| out.stdout)
            });

        let Some(bytes) = png_bytes else {
            return;
        };

        if let Err(err) = std::fs::create_dir_all(&images_dir) {
            warn!(
                "Failed to ensure images directory {} for clipboard paste: {err}",
                images_dir.display()
            );
            return;
        }
        let now_ms = Utc::now().timestamp_millis();
        let file_path = images_dir.join(format!("clipboard_{now_ms}.png"));
        if let Err(err) = std::fs::write(&file_path, &bytes) {
            warn!(
                "Failed to write clipboard PNG {}: {err}",
                file_path.display()
            );
            return;
        }
        let _ = tx.send((chat_mid, StagedAttachment::Image(file_path)));
        ctx.request_repaint();
    });
}

fn render_emoji_picker_drawer(
    ui: &mut Ui,
    chat_mid: &str,
    editor_id: Id,
    view_state: &mut ChatViewState,
    draft: &mut String,
    emoji_cache: &mut ColorEmojiCache,
    palette: &LinePalette,
) {
    if view_state.emoji_picker_tab >= EMOJI_CATEGORIES.len() {
        view_state.emoji_picker_tab = 0;
    }

    let mut close_drawer = false;
    let mut picked_emoji: Option<&'static str> = None;

    TopBottomPanel::bottom("emoji_picker_drawer")
        .exact_height(210.0)
        .frame(
            Frame::new()
                .fill(palette.surface_bg)
                .inner_margin(Margin::symmetric(12, 8)),
        )
        .show_inside(ui, |ui| {
            let drawer_rect = ui.max_rect().expand2(vec2(12.0, 8.0));
            ui.painter().hline(
                drawer_rect.x_range(),
                drawer_rect.min.y + 0.5,
                Stroke::new(1.0_f32, palette.border),
            );

            // Header row + 4 category tabs + close button
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("อีโมจิ")
                        .strong()
                        .color(palette.primary_text),
                );
                ui.add_space(6.0);
                ui.spacing_mut().item_spacing.x = 6.0;
                for (idx, (label, _)) in EMOJI_CATEGORIES.iter().enumerate() {
                    let selected = idx == view_state.emoji_picker_tab;
                    let tab_btn = if selected {
                        Button::new(
                            RichText::new(*label)
                                .small()
                                .strong()
                                .color(palette.on_accent),
                        )
                        .fill(palette.accent)
                        .stroke(Stroke::NONE)
                        .corner_radius(CornerRadius::same(12))
                    } else {
                        Button::new(
                            RichText::new(*label)
                                .small()
                                .color(palette.primary_text),
                        )
                        .fill(palette.surface_subtle)
                        .stroke(Stroke::new(1.0_f32, palette.border))
                        .corner_radius(CornerRadius::same(12))
                    };
                    if ui
                        .add(tab_btn)
                        .on_hover_cursor(CursorIcon::PointingHand)
                        .clicked()
                    {
                        view_state.emoji_picker_tab = idx;
                    }
                }

                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if icons::icon_button(
                        ui,
                        IconKind::Close,
                        26.0,
                        13.0,
                        "ปิดอีโมจิ (Esc)",
                        false,
                        palette,
                    )
                    .clicked()
                    {
                        close_drawer = true;
                    }
                });
            });

            ui.add_space(6.0);

            let emojis = EMOJI_CATEGORIES[view_state.emoji_picker_tab].1;
            let tile_size = 38.0;
            let cols = (ui.available_width() / (tile_size + 4.0)).floor().max(6.0) as usize;
            let ctx = ui.ctx().clone();

            ScrollArea::vertical()
                .id_salt(("emoji_picker_scroll", chat_mid, view_state.emoji_picker_tab))
                .max_height(152.0)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    Grid::new(("emoji_picker_grid", view_state.emoji_picker_tab))
                        .spacing([4.0, 4.0])
                        .show(ui, |ui| {
                            for (idx, em) in emojis.iter().enumerate() {
                                let (rect, resp) = ui.allocate_exact_size(
                                    vec2(tile_size, tile_size),
                                    Sense::click(),
                                );
                                let resp = resp.on_hover_cursor(CursorIcon::PointingHand);
                                if resp.hovered() {
                                    ui.painter().rect_filled(
                                        rect,
                                        CornerRadius::same(8),
                                        palette.hover_chat_bg,
                                    );
                                }

                                if let Some(tex) = emoji_cache.get_or_load_texture(&ctx, em) {
                                    let icon_rect =
                                        Rect::from_center_size(rect.center(), vec2(26.0, 26.0));
                                    Image::new((tex.id(), vec2(26.0, 26.0)))
                                        .fit_to_exact_size(vec2(26.0, 26.0))
                                        .paint_at(ui, icon_rect);
                                } else {
                                    ui.painter().text(
                                        rect.center(),
                                        Align2::CENTER_CENTER,
                                        *em,
                                        FontId::proportional(20.0),
                                        palette.primary_text,
                                    );
                                }

                                if resp.clicked() {
                                    picked_emoji = Some(*em);
                                }

                                if (idx + 1) % cols == 0 {
                                    ui.end_row();
                                }
                            }
                        });
                });
        });

    if close_drawer {
        view_state.emoji_picker_open = false;
    }

    if let Some(em) = picked_emoji {
        draft.push_str(em);
        if let Some(mut state) = egui::widgets::text_edit::TextEditState::load(ui.ctx(), editor_id)
        {
            let end_char = draft.chars().count();
            state
                .cursor
                .set_char_range(Some(egui::text::CCursorRange::one(
                    egui::text::CCursor::new(end_char),
                )));
            state.store(ui.ctx(), editor_id);
        }
        ui.memory_mut(|m| m.request_focus(editor_id));
        ui.ctx().request_repaint();
    }
}

fn render_search_nav_button(
    ui: &mut Ui,
    up: bool,
    enabled: bool,
    tooltip: &str,
    palette: &LinePalette,
) -> egui::Response {
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, mut resp) = ui.allocate_exact_size(vec2(28.0, 28.0), sense);
    if enabled && resp.hovered() {
        ui.painter()
            .rect_filled(rect, CornerRadius::same(8), palette.hover_chat_bg);
    }
    let color = if !enabled {
        palette.muted_text.linear_multiply(0.45)
    } else if resp.hovered() {
        palette.primary_text
    } else {
        palette.muted_text
    };
    let icon_rect = Rect::from_center_size(rect.center(), vec2(14.0, 14.0));
    let stroke = Stroke::new(1.6_f32, color);
    if up {
        ui.painter().add(Shape::line(
            vec![
                pos2(
                    icon_rect.left() + icon_rect.width() * 0.22,
                    icon_rect.top() + icon_rect.height() * 0.64,
                ),
                pos2(
                    icon_rect.left() + icon_rect.width() * 0.50,
                    icon_rect.top() + icon_rect.height() * 0.34,
                ),
                pos2(
                    icon_rect.left() + icon_rect.width() * 0.78,
                    icon_rect.top() + icon_rect.height() * 0.64,
                ),
            ],
            stroke,
        ));
    } else {
        icons::paint_icon(ui.painter(), icon_rect, IconKind::ChevronDown, color, 1.6);
    }

    if enabled {
        resp = resp.on_hover_cursor(CursorIcon::PointingHand);
    }
    resp.on_hover_text(tooltip)
}

fn render_info_panel(
    ui: &mut Ui,
    chat: &ChatSummary,
    messages: &[ChatMessage],
    is_pinned: bool,
    info_panel_open: &mut bool,
    preview_image: &mut ImagePreviewState,
    palette: &LinePalette,
) -> Option<ChatViewAction> {
    let mut action: Option<ChatViewAction> = None;

    SidePanel::right("chat_info_panel")
        .exact_width(260.0)
        .resizable(false)
        .frame(
            Frame::new()
                .fill(palette.sidebar_bg)
                .inner_margin(Margin::symmetric(14, 12)),
        )
        .show_inside(ui, |ui| {
            let panel_rect = ui.max_rect().expand2(vec2(14.0, 12.0));
            ui.painter().vline(
                panel_rect.min.x + 0.5,
                panel_rect.y_range(),
                Stroke::new(1.0_f32, palette.border),
            );

            // Header row
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("ข้อมูลห้องแชท")
                        .size(15.0)
                        .strong()
                        .color(palette.primary_text),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if icons::icon_button(
                        ui,
                        IconKind::Close,
                        28.0,
                        14.0,
                        "ปิดข้อมูลห้องแชท",
                        false,
                        palette,
                    )
                    .clicked()
                    {
                        *info_panel_open = false;
                    }
                });
            });

            ui.add_space(6.0);
            ui.separator();
            ui.add_space(10.0);

            ScrollArea::vertical()
                .id_salt(("chat_info_panel_scroll", &chat.chat_mid))
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    // Centered avatar + name + chat type
                    ui.vertical_centered(|ui| {
                        icons::render_avatar(
                            ui,
                            chat.avatar_local_path.as_deref(),
                            &chat.chat_mid,
                            &chat.name,
                            64.0,
                        );
                        ui.add_space(8.0);
                        ui.add(
                            Label::new(
                                RichText::new(&chat.name)
                                    .size(16.0)
                                    .strong()
                                    .color(palette.primary_text),
                            )
                            .wrap(),
                        );
                        let type_label = match chat.chat_type {
                            ChatType::User => "แชทส่วนตัว",
                            ChatType::Group => "กลุ่ม",
                            ChatType::Room => "ห้องแชท",
                        };
                        ui.label(RichText::new(type_label).small().color(palette.muted_text));
                    });

                    ui.add_space(12.0);

                    // E2EE Shield badge
                    if chat.is_e2ee_enabled {
                        Frame::new()
                            .fill(Color32::from_rgba_unmultiplied(
                                palette.e2ee_badge.r(),
                                palette.e2ee_badge.g(),
                                palette.e2ee_badge.b(),
                                22,
                            ))
                            .stroke(Stroke::new(
                                1.0_f32,
                                Color32::from_rgba_unmultiplied(
                                    palette.e2ee_badge.r(),
                                    palette.e2ee_badge.g(),
                                    palette.e2ee_badge.b(),
                                    70,
                                ),
                            ))
                            .corner_radius(CornerRadius::same(10))
                            .inner_margin(Margin::symmetric(10, 8))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    let (lock_rect, _) =
                                        ui.allocate_exact_size(vec2(14.0, 14.0), Sense::hover());
                                    icons::paint_icon(
                                        ui.painter(),
                                        lock_rect,
                                        IconKind::Lock,
                                        palette.e2ee_badge,
                                        1.6,
                                    );
                                    ui.add(
                                        Label::new(
                                            RichText::new("การเข้ารหัสแบบต้นทางถึงปลายทาง (E2EE)")
                                                .size(11.5)
                                                .strong()
                                                .color(palette.e2ee_badge),
                                        )
                                        .wrap(),
                                    );
                                });
                            });
                        ui.add_space(10.0);
                    }

                    // Real loaded message stats
                    Frame::new()
                        .fill(palette.card_bg)
                        .stroke(Stroke::new(1.0_f32, palette.border))
                        .corner_radius(CornerRadius::same(10))
                        .inner_margin(Margin::symmetric(10, 8))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.label(
                                RichText::new(format!("ข้อความที่โหลดแล้ว: {} ข้อความ", messages.len()))
                                    .small()
                                    .color(palette.primary_text),
                            );
                        });

                    ui.add_space(14.0);

                    // Shared Images Grid (up to 12 most recent cached images)
                    let shared_images: Vec<&PathBuf> = messages
                        .iter()
                        .rev()
                        .filter_map(|m| match &m.content {
                            MessageContent::Image {
                                local_path: Some(p),
                                ..
                            } => Some(p),
                            _ => None,
                        })
                        .take(12)
                        .collect();

                    ui.label(
                        RichText::new(format!("รูปภาพที่แชร์ ({})", shared_images.len()))
                            .small()
                            .strong()
                            .color(palette.muted_text),
                    );
                    ui.add_space(6.0);

                    if shared_images.is_empty() {
                        ui.label(
                            RichText::new("ยังไม่มีรูปภาพที่โหลดแล้ว")
                                .small()
                                .color(palette.muted_text),
                        );
                    } else {
                        for chunk in shared_images.chunks(3) {
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing = vec2(6.0, 6.0);
                                for path in chunk {
                                    let resp = ui
                                        .add(
                                            Image::new(file_uri(path))
                                                .fit_to_exact_size(vec2(68.0, 68.0))
                                                .corner_radius(CornerRadius::same(8))
                                                .sense(Sense::click()),
                                        )
                                        .on_hover_cursor(CursorIcon::PointingHand);
                                    if resp.clicked() {
                                        preview_image.open((*path).clone());
                                    }
                                }
                            });
                            ui.add_space(4.0);
                        }
                    }

                    ui.add_space(14.0);
                    ui.separator();
                    ui.add_space(10.0);

                    // Quick actions: Pin/Unpin & Close tab
                    ui.label(
                        RichText::new("การจัดการแท็บ")
                            .small()
                            .strong()
                            .color(palette.muted_text),
                    );
                    ui.add_space(6.0);

                    let pin_label = if is_pinned {
                        "เลิกปักหมุดแท็บ"
                    } else {
                        "ปักหมุดแท็บ"
                    };
                    if ui
                        .add_sized(
                            [ui.available_width(), 32.0],
                            Button::new(RichText::new(pin_label).color(palette.primary_text))
                                .fill(palette.card_bg)
                                .stroke(Stroke::new(1.0_f32, palette.border))
                                .corner_radius(CornerRadius::same(8)),
                        )
                        .clicked()
                    {
                        action = Some(ChatViewAction::Tab(TabBarAction::TogglePin(
                            chat.chat_mid.clone(),
                        )));
                    }

                    ui.add_space(6.0);

                    if ui
                        .add_sized(
                            [ui.available_width(), 32.0],
                            Button::new(RichText::new("ปิดแท็บนี้").color(palette.error_text))
                                .fill(palette.error_bg)
                                .stroke(Stroke::new(1.0_f32, palette.error_text))
                                .corner_radius(CornerRadius::same(8)),
                        )
                        .clicked()
                    {
                        action = Some(ChatViewAction::Tab(TabBarAction::Close(
                            chat.chat_mid.clone(),
                        )));
                    }
                });
        });

    action
}

fn render_scroll_to_bottom_fab(
    ctx: &Context,
    chat_mid: &str,
    timeline_rect: Rect,
    view_state: &mut ChatViewState,
    palette: &LinePalette,
) {
    let fab_size = 40.0;
    let fab_pos = pos2(
        (timeline_rect.max.x - fab_size - 18.0).max(timeline_rect.min.x + 8.0),
        (timeline_rect.max.y - fab_size - 16.0).max(timeline_rect.min.y + 8.0),
    );

    Area::new(Id::new(("scroll_bottom_fab", chat_mid)))
        .fixed_pos(fab_pos)
        .order(Order::Middle)
        .show(ctx, |ui| {
            let (rect, mut resp) =
                ui.allocate_exact_size(vec2(fab_size, fab_size), Sense::click());
            resp = resp
                .on_hover_cursor(CursorIcon::PointingHand)
                .on_hover_text("เลื่อนไปข้อความล่าสุด");

            let center = rect.center();
            let radius = fab_size * 0.5;

            // Subtle drop shadow
            ui.painter()
                .circle_filled(center + vec2(0.0, 2.5), radius + 0.5, palette.shadow);

            let bg = if resp.hovered() {
                palette.hover_chat_bg
            } else {
                palette.card_bg
            };
            ui.painter().circle(
                center,
                radius,
                bg,
                Stroke::new(1.0_f32, palette.border),
            );

            let icon_rect = Rect::from_center_size(center, vec2(18.0, 18.0));
            icons::paint_icon(
                ui.painter(),
                icon_rect,
                IconKind::ChevronDown,
                palette.primary_text,
                1.8,
            );

            // Unread badge pill above FAB when new messages arrived while scrolled up
            if view_state.unread_while_scrolled_up > 0 {
                let badge_text =
                    icons::format_unread_badge_label(view_state.unread_while_scrolled_up);
                let galley = ui.painter().layout_no_wrap(
                    badge_text.clone(),
                    FontId::proportional(10.0),
                    palette.unread_badge_text,
                );
                let badge_h = 18.0;
                let badge_w =
                    icons::compute_unread_badge_width(&badge_text, galley.size().x, badge_h);
                let badge_center = pos2(rect.right() - 4.0, rect.top() + 2.0);
                let badge_rect = Rect::from_center_size(badge_center, vec2(badge_w, badge_h));
                icons::paint_unread_badge_rect(
                    ui.painter(),
                    badge_rect,
                    galley,
                    palette.unread_badge_bg,
                    palette.unread_badge_text,
                );
            }

            if resp.clicked() {
                view_state.jump_to_bottom_requested = true;
                view_state.unread_while_scrolled_up = 0;
                view_state.is_scrolled_up = false;
                ctx.request_repaint();
            }
        });
}

#[allow(clippy::too_many_arguments)]
fn render_message_row(
    ui: &mut Ui,
    msg: &ChatMessage,
    chat_density: ChatDensity,
    grouped_with_next: bool,
    show_sender: bool,
    show_meta: bool,
    is_search_match: bool,
    is_focused_match: bool,
    max_bubble_w: f32,
    sticker_paths: &HashMap<String, PathBuf>,
    palette: &LinePalette,
    emoji_cache: &mut ColorEmojiCache,
    preview_image: &mut ImagePreviewState,
    on_cmd: &mut dyn FnMut(UiCommand),
    on_toast: &mut dyn FnMut(String, ToastKind),
) -> Rect {
    if let MessageContent::ChatEvent { summary } = &msg.content {
        let label = if summary.trim().is_empty() {
            "เหตุการณ์ในแชท"
        } else {
            summary.trim()
        };
        let resp = ui.vertical_centered(|ui| {
            Frame::new()
                .fill(palette.date_pill_bg)
                .corner_radius(CornerRadius::same(12))
                .inner_margin(Margin::symmetric(12, 4))
                .show(ui, |ui| {
                    ui.set_max_width(max_bubble_w);
                    ui.add(
                        Label::new(
                            RichText::new(label)
                                .small()
                                .color(palette.muted_text),
                        )
                        .wrap(),
                    );
                });
        });
        return resp.response.rect;
    }

    let row_id = ui.make_persistent_id(("msg_row_rect", &msg.id));
    let row_min_x = ui.max_rect().min.x;
    let row_max_x = ui.max_rect().max.x;
    let last_rect: Option<Rect> = ui.ctx().data(|d| d.get_temp(row_id));
    let row_hovered = last_rect
        .map(|r| ui.rect_contains_pointer(r.expand2(vec2(0.0, 2.0))))
        .unwrap_or(false);

    let copyable_text: Option<String> = match &msg.content {
        MessageContent::Text(txt) => Some(txt.clone()),
        MessageContent::Flex {
            alt_text,
            flex_json,
        } => {
            let plain = extract_flex_plain_text(alt_text, flex_json);
            (!plain.is_empty()).then_some(plain)
        }
        MessageContent::Location {
            title,
            address,
            latitude,
            longitude,
        } => {
            let mut parts = Vec::new();
            if !title.trim().is_empty() {
                parts.push(title.trim().to_string());
            }
            if !address.trim().is_empty() {
                parts.push(address.trim().to_string());
            }
            parts.push(format!("{latitude:.5}, {longitude:.5}"));
            Some(parts.join("\n"))
        }
        MessageContent::File { file_name, .. } => {
            (!file_name.trim().is_empty()).then(|| file_name.clone())
        }
        MessageContent::Call {
            is_video,
            is_group,
            status,
            duration_ms,
        } => Some(format_call_label(*is_video, *is_group, status, *duration_ms)),
        MessageContent::Contact { display_name, mid } => {
            let text = if !display_name.trim().is_empty() {
                display_name.trim()
            } else {
                mid.trim()
            };
            (!text.is_empty()).then(|| text.to_string())
        }
        _ => None,
    };

    let bubble_radius = if msg.is_outgoing {
        CornerRadius {
            nw: 16,
            ne: 16,
            sw: 16,
            se: if grouped_with_next { 16 } else { 4 },
        }
    } else {
        CornerRadius {
            nw: 16,
            ne: 16,
            se: 16,
            sw: if grouped_with_next { 16 } else { 4 },
        }
    };
    let bubble_padding = match chat_density {
        ChatDensity::Comfortable => Margin::symmetric(14, 10),
        ChatDensity::Compact => Margin::symmetric(12, 8),
    };

    let row_resp = ui.scope(|ui| {
        if msg.is_outgoing {
            ui.with_layout(Layout::right_to_left(Align::BOTTOM), |ui| {
                let body_rect = render_message_body(
                    ui,
                    msg,
                    bubble_radius,
                    bubble_padding,
                    max_bubble_w,
                    sticker_paths,
                    palette,
                    emoji_cache,
                    preview_image,
                    on_cmd,
                    on_toast,
                );
                if is_search_match {
                    let ring_width = if is_focused_match { 2.5_f32 } else { 1.5_f32 };
                    ui.painter().rect_stroke(
                        body_rect.expand(2.0),
                        bubble_radius,
                        Stroke::new(ring_width, palette.accent),
                        StrokeKind::Outside,
                    );
                }
                if show_meta {
                    render_message_meta(ui, msg, palette, Align::Max);
                }
                if row_hovered {
                    if let Some(txt) = copyable_text.as_deref() {
                        render_copy_button(ui, txt, palette, on_toast);
                    }
                }
            });
        } else {
            ui.vertical(|ui| {
                if show_sender {
                    let sender_label = msg
                        .sender_name
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .unwrap_or(&msg.sender_mid);
                    ui.label(
                        RichText::new(sender_label)
                            .small()
                            .strong()
                            .color(palette.muted_text),
                    );
                    ui.add_space(2.0);
                }

                ui.with_layout(Layout::left_to_right(Align::BOTTOM), |ui| {
                    let body_rect = render_message_body(
                        ui,
                        msg,
                        bubble_radius,
                        bubble_padding,
                        max_bubble_w,
                        sticker_paths,
                        palette,
                        emoji_cache,
                        preview_image,
                        on_cmd,
                        on_toast,
                    );
                    if is_search_match {
                        let ring_width = if is_focused_match { 2.5_f32 } else { 1.5_f32 };
                        ui.painter().rect_stroke(
                            body_rect.expand(2.0),
                            bubble_radius,
                            Stroke::new(ring_width, palette.accent),
                            StrokeKind::Outside,
                        );
                    }
                    if show_meta {
                        render_message_meta(ui, msg, palette, Align::Min);
                    }
                    if row_hovered {
                        if let Some(txt) = copyable_text.as_deref() {
                            render_copy_button(ui, txt, palette, on_toast);
                        }
                    }
                });
            });
        }
    });

    let r = row_resp.response.rect;
    let full_row_rect = Rect::from_min_max(pos2(row_min_x, r.min.y), pos2(row_max_x, r.max.y));
    ui.ctx()
        .data_mut(|d| d.insert_temp(row_id, full_row_rect));
    full_row_rect
}

fn render_copy_button(
    ui: &mut Ui,
    text: &str,
    palette: &LinePalette,
    on_toast: &mut dyn FnMut(String, ToastKind),
) {
    let resp = icons::icon_button(
        ui,
        IconKind::Copy,
        28.0,
        14.0,
        "คัดลอกข้อความ",
        false,
        palette,
    );
    if resp.clicked() {
        ui.ctx().copy_text(text.to_string());
        on_toast("คัดลอกข้อความแล้ว".to_string(), ToastKind::Info);
    }
}

fn render_message_meta(ui: &mut Ui, msg: &ChatMessage, palette: &LinePalette, align: Align) {
    let time_str = format_time_hm(msg.created_at);
    ui.with_layout(Layout::top_down(align), |ui| {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 3.0;
            if msg.is_outgoing {
                let (check_rect, _) = ui.allocate_exact_size(vec2(11.0, 11.0), Sense::hover());
                icons::paint_icon(
                    ui.painter(),
                    check_rect,
                    IconKind::Check,
                    palette.accent,
                    1.5,
                );
            }
            ui.label(
                RichText::new(time_str)
                    .size(11.5)
                    .color(palette.muted_text),
            );
        });
    });
}

#[allow(clippy::too_many_arguments)]
fn render_message_body(
    ui: &mut Ui,
    msg: &ChatMessage,
    bubble_radius: CornerRadius,
    bubble_padding: Margin,
    max_bubble_w: f32,
    sticker_paths: &HashMap<String, PathBuf>,
    palette: &LinePalette,
    emoji_cache: &mut ColorEmojiCache,
    preview_image: &mut ImagePreviewState,
    on_cmd: &mut dyn FnMut(UiCommand),
    on_toast: &mut dyn FnMut(String, ToastKind),
) -> Rect {
    let (bubble_bg, text_color) = if msg.is_outgoing {
        (palette.outgoing_bubble, palette.outgoing_text)
    } else {
        (palette.incoming_bubble, palette.incoming_text)
    };

    let inner = ui.scope(|ui| match &msg.content {
        MessageContent::Text(txt) => {
            Frame::new()
                .fill(bubble_bg)
                .corner_radius(bubble_radius)
                .inner_margin(bubble_padding)
                .show(ui, |ui| {
                    ui.set_max_width(max_bubble_w);
                    if msg.is_outgoing {
                        ui.visuals_mut().selection.bg_fill =
                            Color32::from_rgba_unmultiplied(255, 255, 255, 96);
                        ui.visuals_mut().selection.stroke = Stroke::new(1.0_f32, Color32::WHITE);
                    } else {
                        ui.visuals_mut().selection.bg_fill = Color32::from_rgba_unmultiplied(
                            palette.accent.r(),
                            palette.accent.g(),
                            palette.accent.b(),
                            72,
                        );
                        ui.visuals_mut().selection.stroke =
                            Stroke::new(1.0_f32, palette.primary_text);
                    }

                    let emoji_size = ui.text_style_height(&egui::TextStyle::Body) * 1.15;
                    let label_resp = emoji::render_rich_emoji_text(
                        ui,
                        txt,
                        text_color,
                        emoji_size,
                        emoji_cache,
                    );
                    label_resp.context_menu(|ui| {
                        if ui.button("คัดลอกข้อความ").clicked() {
                            ui.ctx().copy_text(txt.clone());
                            on_toast("คัดลอกข้อความแล้ว".to_string(), ToastKind::Info);
                            ui.close_menu();
                        }
                        if !msg.is_outgoing {
                            if let Some(sender_name) =
                                msg.sender_name.as_deref().filter(|s| !s.is_empty())
                            {
                                if ui.button("คัดลอกชื่อผู้ส่ง").clicked() {
                                    ui.ctx().copy_text(sender_name.to_string());
                                    on_toast("คัดลอกชื่อผู้ส่งแล้ว".to_string(), ToastKind::Info);
                                    ui.close_menu();
                                }
                            }
                        }
                    });
                });
        }

        MessageContent::Image { local_path, .. } => {
            if let Some(path) = local_path {
                let resp = ui
                    .add(
                        Image::new(file_uri(path))
                            .fit_to_original_size(1.0)
                            .max_width(260.0)
                            .max_height(260.0)
                            .corner_radius(CornerRadius::same(12))
                            .sense(Sense::click()),
                    )
                    .on_hover_cursor(CursorIcon::PointingHand);
                if resp.clicked() {
                    preview_image.open(path.clone());
                }
                let path_clone = path.clone();
                resp.context_menu(|ui| {
                    if ui.button("ดูรูปภาพ").clicked() {
                        preview_image.open(path_clone.clone());
                        ui.close_menu();
                    }
                    if ui.button("เปิดไฟล์").clicked() {
                        open_local_file(&path_clone, on_toast);
                        ui.close_menu();
                    }
                    if ui.button("คัดลอกชื่อไฟล์").clicked() {
                        let name = path_clone
                            .file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or("image");
                        ui.ctx().copy_text(name.to_string());
                        on_toast("คัดลอกชื่อไฟล์แล้ว".to_string(), ToastKind::Info);
                        ui.close_menu();
                    }
                });
            } else {
                Frame::new()
                    .fill(bubble_bg)
                    .corner_radius(bubble_radius)
                    .inner_margin(Margin::symmetric(14, 12))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(
                                RichText::new("กำลังโหลดรูปภาพ...")
                                    .small()
                                    .color(text_color),
                            );
                        });
                    });
            }
        }

        MessageContent::Sticker {
            sticker_id,
            local_path,
            ..
        } => {
            let resolved = local_path
                .as_ref()
                .or_else(|| sticker_paths.get(sticker_id));

            if let Some(path) = resolved {
                ui.add(
                    Image::new(file_uri(path))
                        .fit_to_original_size(1.0)
                        .max_width(128.0)
                        .max_height(128.0),
                );
            } else {
                Frame::new()
                    .fill(palette.card_bg)
                    .corner_radius(CornerRadius::same(10))
                    .stroke(Stroke::new(1.0_f32, palette.border))
                    .inner_margin(Margin::symmetric(12, 10))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(
                                RichText::new(format!("[Sticker #{sticker_id}]"))
                                    .small()
                                    .color(palette.muted_text),
                            );
                        });
                    });
            }
        }

        MessageContent::Video {
            message_id,
            duration_ms,
            preview_local_path,
            local_path,
        } => {
            let media_id = if message_id.is_empty() {
                msg.id.clone()
            } else {
                message_id.clone()
            };
            Frame::new()
                .fill(palette.card_bg)
                .stroke(Stroke::new(1.0_f32, palette.border))
                .corner_radius(CornerRadius::same(12))
                .inner_margin(Margin::same(10))
                .show(ui, |ui| {
                    ui.set_max_width(max_bubble_w.clamp(220.0, 280.0));
                    ui.vertical(|ui| {
                        if let Some(prev_path) = preview_local_path {
                            ui.add(
                                Image::new(file_uri(prev_path))
                                    .fit_to_original_size(1.0)
                                    .max_width(240.0)
                                    .max_height(150.0)
                                    .corner_radius(CornerRadius::same(8)),
                            );
                        } else {
                            Frame::new()
                                .fill(palette.surface_subtle)
                                .corner_radius(CornerRadius::same(8))
                                .inner_margin(Margin::symmetric(14, 22))
                                .show(ui, |ui| {
                                    ui.set_min_width(220.0);
                                    ui.vertical_centered(|ui| {
                                        ui.label(
                                            RichText::new("▶ วิดีโอ")
                                                .strong()
                                                .size(15.0)
                                                .color(palette.primary_text),
                                        );
                                    });
                                });
                        }

                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("วิดีโอ")
                                    .strong()
                                    .color(palette.primary_text),
                            );
                            if let Some(ms) = duration_ms {
                                ui.label(
                                    RichText::new(format_duration_ms(*ms))
                                        .small()
                                        .color(palette.muted_text),
                                );
                            }
                        });
                        ui.add_space(4.0);

                        if let Some(path) = local_path {
                            let btn = Button::new(
                                RichText::new("เปิดวิดีโอ")
                                    .strong()
                                    .color(palette.on_accent),
                            )
                            .fill(palette.accent)
                            .corner_radius(CornerRadius::same(8));
                            if ui.add(btn).clicked() {
                                open_local_file(path, on_toast);
                            }
                        } else {
                            let btn = Button::new(
                                RichText::new("ดาวน์โหลดและเปิด").color(palette.primary_text),
                            )
                            .fill(palette.surface_subtle)
                            .stroke(Stroke::new(1.0_f32, palette.border))
                            .corner_radius(CornerRadius::same(8));
                            if ui.add(btn).clicked() {
                                on_cmd(UiCommand::DownloadMedia {
                                    message_id: media_id,
                                    kind: MediaKind::Video,
                                    suggested_filename: None,
                                    open_after: true,
                                });
                            }
                        }
                    });
                });
        }

        MessageContent::Audio {
            message_id,
            duration_ms,
            local_path,
        } => {
            let media_id = if message_id.is_empty() {
                msg.id.clone()
            } else {
                message_id.clone()
            };
            Frame::new()
                .fill(palette.card_bg)
                .stroke(Stroke::new(1.0_f32, palette.border))
                .corner_radius(CornerRadius::same(14))
                .inner_margin(Margin::symmetric(12, 10))
                .show(ui, |ui| {
                    ui.set_max_width(max_bubble_w.clamp(210.0, 300.0));
                    ui.horizontal(|ui| {
                        ui.vertical(|ui| {
                            ui.label(
                                RichText::new("ข้อความเสียง")
                                    .strong()
                                    .color(palette.primary_text),
                            );
                            if let Some(ms) = duration_ms {
                                ui.label(
                                    RichText::new(format_duration_ms(*ms))
                                        .small()
                                        .color(palette.muted_text),
                                );
                            }
                        });
                        ui.add_space(10.0);
                        if let Some(path) = local_path {
                            let btn = Button::new(
                                RichText::new("เล่นเสียง")
                                    .strong()
                                    .color(palette.on_accent),
                            )
                            .fill(palette.accent)
                            .corner_radius(CornerRadius::same(8));
                            if ui.add(btn).clicked() {
                                open_local_file(path, on_toast);
                            }
                        } else {
                            let btn = Button::new(
                                RichText::new("ดาวน์โหลดและเล่น").color(palette.primary_text),
                            )
                            .fill(palette.surface_subtle)
                            .stroke(Stroke::new(1.0_f32, palette.border))
                            .corner_radius(CornerRadius::same(8));
                            if ui.add(btn).clicked() {
                                on_cmd(UiCommand::DownloadMedia {
                                    message_id: media_id,
                                    kind: MediaKind::Audio,
                                    suggested_filename: None,
                                    open_after: true,
                                });
                            }
                        }
                    });
                });
        }

        MessageContent::File {
            message_id,
            file_name,
            file_size,
            local_path,
        } => {
            let media_id = if message_id.is_empty() {
                msg.id.clone()
            } else {
                message_id.clone()
            };
            let display_name = if file_name.trim().is_empty() {
                "ไฟล์แนบ"
            } else {
                file_name.trim()
            };
            let card_resp = ui
                .scope_builder(
                    UiBuilder::new()
                        .id_salt(("file_card", &msg.id))
                        .sense(Sense::click()),
                    |ui| {
                        Frame::new()
                            .fill(palette.card_bg)
                            .stroke(Stroke::new(1.0_f32, palette.border))
                            .corner_radius(CornerRadius::same(12))
                            .inner_margin(Margin::symmetric(14, 10))
                            .show(ui, |ui| {
                                ui.set_max_width(max_bubble_w.clamp(220.0, 320.0));
                                ui.vertical(|ui| {
                                    ui.add(
                                        Label::new(
                                            RichText::new(display_name)
                                                .strong()
                                                .color(palette.primary_text),
                                        )
                                        .wrap()
                                        .selectable(true),
                                    );
                                    ui.label(
                                        RichText::new(format!(
                                            "ไฟล์  •  {}",
                                            format_file_size(*file_size)
                                        ))
                                        .small()
                                        .color(palette.muted_text),
                                    );
                                    ui.add_space(6.0);
                                    if let Some(path) = local_path {
                                        let btn = Button::new(
                                            RichText::new("เปิดไฟล์")
                                                .strong()
                                                .color(palette.on_accent),
                                        )
                                        .fill(palette.accent)
                                        .corner_radius(CornerRadius::same(8));
                                        if ui.add(btn).clicked() {
                                            open_local_file(path, on_toast);
                                        }
                                    } else {
                                        let btn = Button::new(
                                            RichText::new("ดาวน์โหลดและเปิด")
                                                .color(palette.primary_text),
                                        )
                                        .fill(palette.surface_subtle)
                                        .stroke(Stroke::new(1.0_f32, palette.border))
                                        .corner_radius(CornerRadius::same(8));
                                        if ui.add(btn).clicked() {
                                            on_cmd(UiCommand::DownloadMedia {
                                                message_id: media_id.clone(),
                                                kind: MediaKind::File,
                                                suggested_filename: (!file_name.trim().is_empty())
                                                    .then(|| file_name.clone()),
                                                open_after: true,
                                            });
                                        }
                                    }
                                });
                            });
                    },
                )
                .response;

            let local_path_clone = local_path.clone();
            let file_name_owned = display_name.to_string();
            let raw_file_name = file_name.clone();
            card_resp.context_menu(|ui| {
                if let Some(path) = &local_path_clone {
                    if ui.button("เปิดไฟล์").clicked() {
                        open_local_file(path, on_toast);
                        ui.close_menu();
                    }
                } else if ui.button("เปิดไฟล์").clicked() {
                    on_cmd(UiCommand::DownloadMedia {
                        message_id: media_id.clone(),
                        kind: MediaKind::File,
                        suggested_filename: (!raw_file_name.trim().is_empty())
                            .then(|| raw_file_name.clone()),
                        open_after: true,
                    });
                    ui.close_menu();
                }
                if ui.button("คัดลอกชื่อไฟล์").clicked() {
                    ui.ctx().copy_text(file_name_owned.clone());
                    on_toast("คัดลอกชื่อไฟล์แล้ว".to_string(), ToastKind::Info);
                    ui.close_menu();
                }
            });
        }

        MessageContent::Location {
            title,
            address,
            latitude,
            longitude,
        } => {
            let heading = if title.trim().is_empty() {
                "ตำแหน่งที่ตั้ง"
            } else {
                title.trim()
            };
            Frame::new()
                .fill(palette.card_bg)
                .stroke(Stroke::new(1.0_f32, palette.border))
                .corner_radius(CornerRadius::same(12))
                .inner_margin(Margin::symmetric(14, 10))
                .show(ui, |ui| {
                    ui.set_max_width(max_bubble_w.clamp(220.0, 320.0));
                    ui.vertical(|ui| {
                        ui.add(
                            Label::new(
                                RichText::new(heading)
                                    .strong()
                                    .color(palette.primary_text),
                            )
                            .wrap()
                            .selectable(true),
                        );
                        if !address.trim().is_empty() {
                            ui.add(
                                Label::new(
                                    RichText::new(address.trim())
                                        .small()
                                        .color(palette.muted_text),
                                )
                                .wrap()
                                .selectable(true),
                            );
                        }
                        ui.label(
                            RichText::new(format!("{latitude:.5}, {longitude:.5}"))
                                .size(11.0)
                                .monospace()
                                .color(palette.muted_text),
                        );
                        ui.add_space(6.0);
                        let map_btn = Button::new(
                            RichText::new("เปิดในแผนที่")
                                .strong()
                                .color(palette.on_accent),
                        )
                        .fill(palette.accent)
                        .corner_radius(CornerRadius::same(8));
                        if ui.add(map_btn).clicked() {
                            let url = format!(
                                "https://www.openstreetmap.org/?mlat={latitude:.6}&mlon={longitude:.6}#map=16/{latitude:.6}/{longitude:.6}"
                            );
                            if let Err(err) = flex_view::open_external_url(&url) {
                                warn!("Failed to open OpenStreetMap URL: {err}");
                                on_toast(format!("เปิดแผนที่ไม่สำเร็จ: {err}"), ToastKind::Error);
                            }
                        }
                    });
                });
        }

        MessageContent::Flex {
            alt_text,
            flex_json,
        } => {
            flex_view::render_flex_message(
                ui,
                &msg.chat_mid,
                alt_text,
                flex_json,
                max_bubble_w,
                palette,
                on_cmd,
                on_toast,
            );
        }

        MessageContent::Call {
            is_video,
            is_group,
            status,
            duration_ms,
        } => {
            let label = format_call_label(*is_video, *is_group, status, *duration_ms);
            let dot_color = match status.trim().to_ascii_uppercase().as_str() {
                "NO_ANSWER" | "CANCELED" | "REJECTED" | "BUSY" => palette.error_text,
                "GROUP_STARTED" => palette.e2ee_badge,
                _ => palette.accent,
            };
            Frame::new()
                .fill(palette.card_bg)
                .stroke(Stroke::new(1.0_f32, palette.border))
                .corner_radius(CornerRadius::same(12))
                .inner_margin(Margin::symmetric(12, 10))
                .show(ui, |ui| {
                    ui.set_max_width(max_bubble_w.clamp(180.0, 300.0));
                    ui.horizontal(|ui| {
                        let (dot_rect, _) =
                            ui.allocate_exact_size(vec2(10.0, 10.0), Sense::hover());
                        ui.painter()
                            .circle_filled(dot_rect.center(), 4.5, dot_color);
                        ui.add_space(4.0);
                        ui.vertical(|ui| {
                            ui.add(
                                Label::new(
                                    RichText::new(label)
                                        .strong()
                                        .color(palette.primary_text),
                                )
                                .wrap()
                                .selectable(true),
                            );
                            ui.label(
                                RichText::new("ประวัติการโทร")
                                    .small()
                                    .color(palette.muted_text),
                            );
                        });
                    });
                });
        }

        MessageContent::Contact { mid, display_name } => {
            let shown_name = if !display_name.trim().is_empty() {
                display_name.trim()
            } else if !mid.trim().is_empty() {
                mid.trim()
            } else {
                "รายชื่อ"
            };
            Frame::new()
                .fill(palette.card_bg)
                .stroke(Stroke::new(1.0_f32, palette.border))
                .corner_radius(CornerRadius::same(12))
                .inner_margin(Margin::symmetric(12, 10))
                .show(ui, |ui| {
                    ui.set_max_width(max_bubble_w.clamp(200.0, 300.0));
                    ui.horizontal(|ui| {
                        let (badge_rect, _) =
                            ui.allocate_exact_size(vec2(36.0, 36.0), Sense::hover());
                        ui.painter().circle_filled(
                            badge_rect.center(),
                            18.0,
                            avatar_color(mid),
                        );
                        ui.painter().text(
                            badge_rect.center(),
                            Align2::CENTER_CENTER,
                            initial_char(shown_name),
                            FontId::proportional(15.0),
                            Color32::WHITE,
                        );
                        ui.add_space(6.0);
                        ui.vertical(|ui| {
                            ui.label(
                                RichText::new("รายชื่อที่แชร์")
                                    .small()
                                    .color(palette.muted_text),
                            );
                            ui.add(
                                Label::new(
                                    RichText::new(shown_name)
                                        .strong()
                                        .color(palette.primary_text),
                                )
                                .wrap()
                                .selectable(true),
                            );
                        });
                    });
                });
        }

        MessageContent::ChatEvent { .. } => {
            // Rendered centered in `render_message_row` before bubble alignment.
        }

        MessageContent::Unsupported(label) => {
            Frame::new()
                .fill(bubble_bg)
                .corner_radius(bubble_radius)
                .inner_margin(bubble_padding)
                .show(ui, |ui| {
                    ui.set_max_width(max_bubble_w);
                    ui.add(
                        Label::new(
                            RichText::new(format!("[ไม่รองรับข้อความประเภท: {label}]"))
                                .italics()
                                .color(if msg.is_outgoing {
                                    palette.outgoing_text
                                } else {
                                    palette.muted_text
                                }),
                        )
                        .wrap(),
                    );
                });
        }
    });
    inner.response.rect
}

/// Render a full-screen lightbox modal displaying a zoomable, saveable preview of a chat image.
pub fn render_image_preview_modal(
    ctx: &Context,
    preview: &mut ImagePreviewState,
    palette: &LinePalette,
    toast_tx: &Sender<(String, ToastKind)>,
    on_toast: &mut dyn FnMut(String, ToastKind),
) {
    let Some(path) = preview.path.clone() else {
        return;
    };

    if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
        preview.close();
        return;
    }

    let screen_rect = ctx.screen_rect();
    let mut close_requested = false;

    // Full-screen dark dim backdrop; clicking outside closes preview
    Area::new(Id::new("image_preview_backdrop"))
        .fixed_pos(screen_rect.min)
        .order(Order::Middle)
        .show(ctx, |ui| {
            let (rect, resp) = ui.allocate_exact_size(screen_rect.size(), Sense::click());
            ui.painter()
                .rect_filled(rect, CornerRadius::ZERO, Color32::from_black_alpha(185));
            if resp.clicked() {
                close_requested = true;
            }
        });

    let modal_w = (screen_rect.width() - 64.0).clamp(360.0, 920.0);
    let modal_h = (screen_rect.height() - 64.0).clamp(320.0, 720.0);
    let toolbar_h = 50.0;
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("image.png")
        .to_string();

    Window::new("image_preview_modal")
        .title_bar(false)
        .collapsible(false)
        .resizable(false)
        .order(Order::Foreground)
        .anchor(Align2::CENTER_CENTER, [0.0, 0.0])
        .fixed_size(vec2(modal_w, modal_h))
        .frame(
            Frame::new()
                .fill(palette.card_bg)
                .stroke(Stroke::new(1.0_f32, palette.border))
                .corner_radius(CornerRadius::same(14))
                .shadow(Shadow {
                    offset: [0, 10],
                    blur: 28,
                    spread: 0,
                    color: Color32::from_black_alpha(90),
                })
                .inner_margin(Margin::ZERO),
        )
        .show(ctx, |ui| {
            ui.set_min_size(vec2(modal_w, modal_h));
            ui.set_max_size(vec2(modal_w, modal_h));

            // Top toolbar
            Frame::new()
                .fill(palette.surface_bg)
                .corner_radius(CornerRadius {
                    nw: 14,
                    ne: 14,
                    sw: 0,
                    se: 0,
                })
                .inner_margin(Margin::symmetric(14, 0))
                .show(ui, |ui| {
                    ui.set_width((modal_w - 28.0).max(200.0));
                    ui.set_height(toolbar_h);
                    let bar_rect = ui.max_rect().expand2(vec2(14.0, 0.0));

                    ui.horizontal_centered(|ui| {
                        ui.set_height(toolbar_h);
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;

                            if icons::icon_button(
                                ui,
                                IconKind::Close,
                                32.0,
                                16.0,
                                "ปิด (Esc)",
                                false,
                                palette,
                            )
                            .clicked()
                            {
                                close_requested = true;
                            }

                            // Save button with IconKind::Save + "บันทึก"
                            let save_resp = ui
                                .scope_builder(
                                    UiBuilder::new()
                                        .id_salt("image_preview_save_btn")
                                        .sense(Sense::click()),
                                    |ui| {
                                        let hovered = ui.rect_contains_pointer(ui.max_rect());
                                        Frame::new()
                                            .fill(if hovered {
                                                palette.accent_hover
                                            } else {
                                                palette.accent
                                            })
                                            .corner_radius(CornerRadius::same(8))
                                            .inner_margin(Margin::symmetric(10, 6))
                                            .show(ui, |ui| {
                                                ui.horizontal(|ui| {
                                                    ui.spacing_mut().item_spacing.x = 6.0;
                                                    let (ic_rect, _) = ui.allocate_exact_size(
                                                        vec2(14.0, 14.0),
                                                        Sense::hover(),
                                                    );
                                                    icons::paint_icon(
                                                        ui.painter(),
                                                        ic_rect,
                                                        IconKind::Save,
                                                        palette.on_accent,
                                                        1.6,
                                                    );
                                                    ui.label(
                                                        RichText::new("บันทึก")
                                                            .small()
                                                            .strong()
                                                            .color(palette.on_accent),
                                                    );
                                                });
                                            });
                                    },
                                )
                                .response
                                .on_hover_cursor(CursorIcon::PointingHand)
                                .on_hover_text("บันทึกรูปภาพไปยังเครื่อง");

                            if save_resp.clicked() {
                                on_toast(
                                    "กำลังเปิดหน้าต่างบันทึกรูปภาพ...".to_string(),
                                    ToastKind::Info,
                                );
                                let src_path = path.clone();
                                let suggested_name = file_name.clone();
                                let tx = toast_tx.clone();
                                let ctx_clone = ctx.clone();
                                std::thread::spawn(move || {
                                    if let Some(dest) = rfd::FileDialog::new()
                                        .set_file_name(&suggested_name)
                                        .save_file()
                                    {
                                        match std::fs::copy(&src_path, &dest) {
                                            Ok(_) => {
                                                let _ = tx.send((
                                                    "บันทึกรูปภาพสำเร็จ".to_string(),
                                                    ToastKind::Info,
                                                ));
                                            }
                                            Err(err) => {
                                                warn!(
                                                    "Failed to save preview image to {}: {err}",
                                                    dest.display()
                                                );
                                                let _ = tx.send((
                                                    format!("บันทึกรูปภาพไม่สำเร็จ: {err}"),
                                                    ToastKind::Error,
                                                ));
                                            }
                                        }
                                        ctx_clone.request_repaint();
                                    }
                                });
                            }

                            if icons::icon_button(
                                ui,
                                IconKind::ZoomIn,
                                32.0,
                                16.0,
                                "ซูมเข้า",
                                false,
                                palette,
                            )
                            .clicked()
                            {
                                preview.zoom = clamp_preview_zoom(preview.zoom + 0.25);
                            }

                            let pct_label = format!("{}%", (preview.zoom * 100.0).round() as i32);
                            let reset_btn = Button::new(
                                RichText::new(pct_label)
                                    .small()
                                    .strong()
                                    .color(palette.primary_text),
                            )
                            .fill(palette.surface_subtle)
                            .stroke(Stroke::new(1.0_f32, palette.border))
                            .corner_radius(CornerRadius::same(8))
                            .min_size(vec2(52.0, 28.0));
                            if ui
                                .add(reset_btn)
                                .on_hover_cursor(CursorIcon::PointingHand)
                                .on_hover_text("รีเซ็ตขนาด 100%")
                                .clicked()
                            {
                                preview.zoom = 1.0;
                            }

                            if icons::icon_button(
                                ui,
                                IconKind::ZoomOut,
                                32.0,
                                16.0,
                                "ซูมออก",
                                false,
                                palette,
                            )
                            .clicked()
                            {
                                preview.zoom = clamp_preview_zoom(preview.zoom - 0.25);
                            }

                            // Left: truncated filename
                            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                                ui.add(
                                    Label::new(
                                        RichText::new(&file_name)
                                            .strong()
                                            .color(palette.primary_text),
                                    )
                                    .truncate(),
                                );
                            });
                        });
                    });

                    ui.painter().hline(
                        bar_rect.x_range(),
                        bar_rect.max.y - 0.5,
                        Stroke::new(1.0_f32, palette.border),
                    );
                });

            // Scrollable image viewport
            let viewport_size = vec2(
                (modal_w - 24.0).max(200.0),
                (modal_h - toolbar_h - 24.0).max(160.0),
            );
            Frame::new()
                .fill(palette.chat_bg)
                .corner_radius(CornerRadius {
                    nw: 0,
                    ne: 0,
                    sw: 14,
                    se: 14,
                })
                .inner_margin(Margin::same(12))
                .show(ui, |ui| {
                    ui.set_min_size(viewport_size);
                    ui.set_max_size(viewport_size);
                    ScrollArea::both()
                        .id_salt(("image_preview_scroll", &path))
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            if (preview.zoom - 1.0).abs() < 0.001 {
                                ui.centered_and_justified(|ui| {
                                    ui.add(
                                        Image::new(file_uri(&path))
                                            .max_size(viewport_size)
                                            .corner_radius(CornerRadius::same(8)),
                                    );
                                });
                            } else {
                                ui.vertical_centered(|ui| {
                                    ui.add(
                                        Image::new(file_uri(&path))
                                            .fit_to_original_size(preview.zoom)
                                            .corner_radius(CornerRadius::same(8)),
                                    );
                                });
                            }
                        });
                });
        });

    if close_requested {
        preview.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_msg(id: &str, sender: &str, is_outgoing: bool, created_at: i64) -> ChatMessage {
        ChatMessage {
            id: id.to_string(),
            chat_mid: "c_1".to_string(),
            sender_mid: sender.to_string(),
            sender_name: Some("Tester".to_string()),
            is_outgoing,
            content: MessageContent::Text("hello".to_string()),
            created_at,
            is_e2ee: true,
        }
    }

    fn local_ms(year: i32, month: u32, day: u32, hour: u32, min: u32, sec: u32) -> i64 {
        Local
            .with_ymd_and_hms(year, month, day, hour, min, sec)
            .single()
            .expect("valid local datetime")
            .timestamp_millis()
    }

    #[test]
    fn message_grouping_and_thai_date_divider() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 14).expect("valid date");

        assert_eq!(
            format_date_divider(local_ms(2026, 12, 14, 10, 0, 0), today),
            "วันนี้"
        );
        assert_eq!(
            format_date_divider(local_ms(2026, 12, 13, 23, 59, 0), today),
            "เมื่อวาน"
        );
        assert_eq!(
            format_date_divider(local_ms(2026, 12, 10, 12, 0, 0), today),
            "10 ธ.ค."
        );
        assert_eq!(
            format_date_divider(local_ms(2025, 12, 14, 12, 0, 0), today),
            "14 ธ.ค. 2025"
        );
        assert_eq!(format_date_divider(0, today), "");

        let t0 = local_ms(2026, 12, 14, 10, 0, 0);
        let t_within = local_ms(2026, 12, 14, 10, 2, 30);
        let t_late = local_ms(2026, 12, 14, 10, 4, 0);

        let m1 = mk_msg("1", "u_a", false, t0);
        let m2 = mk_msg("2", "u_a", false, t_within);
        let m3 = mk_msg("3", "u_a", false, t_late);
        let m_other_sender = mk_msg("4", "u_b", false, t_within);
        let m_outgoing = mk_msg("5", "u_a", true, t_within);

        assert!(should_group_with_previous(&m1, &m2));
        assert!(!should_group_with_previous(&m1, &m3));
        assert!(!should_group_with_previous(&m1, &m_other_sender));
        assert!(!should_group_with_previous(&m1, &m_outgoing));

        // Midnight crossing must not group even if within 3 minutes
        let late_night = mk_msg("6", "u_a", false, local_ms(2026, 12, 13, 23, 59, 30));
        let early_morning = mk_msg("7", "u_a", false, local_ms(2026, 12, 14, 0, 0, 30));
        assert!(!should_group_with_previous(&late_night, &early_morning));

        // ChatEvent system pills must never group with adjacent regular bubbles
        let mut event_msg = mk_msg("8", "u_a", false, t_within);
        event_msg.content = MessageContent::ChatEvent {
            summary: "สมชาย ปักหมุดข้อความ".to_string(),
        };
        assert!(!should_group_with_previous(&m1, &event_msg));
        assert!(!should_group_with_previous(&event_msg, &m2));
    }

    #[test]
    fn staged_image_validation_accepts_supported_extensions() {
        assert!(is_supported_image_path(Path::new("/tmp/photo.png")));
        assert!(is_supported_image_path(Path::new("/tmp/photo.JPG")));
        assert!(is_supported_image_path(Path::new("/tmp/photo.Jpeg")));
        assert!(is_supported_image_path(Path::new("/tmp/photo.webp")));
        assert!(!is_supported_image_path(Path::new("/tmp/doc.pdf")));
        assert!(!is_supported_image_path(Path::new("/tmp/anim.gif")));
        assert!(!is_supported_image_path(Path::new("/tmp/no_extension")));
    }

    #[test]
    fn format_duration_and_file_size_helpers_work() {
        assert_eq!(format_duration_ms(0), "0:00");
        assert_eq!(format_duration_ms(45_000), "0:45");
        assert_eq!(format_duration_ms(125_000), "2:05");
        assert_eq!(format_duration_ms(3_661_000), "1:01:01");

        assert_eq!(format_file_size(512), "512 B");
        assert_eq!(format_file_size(2_048), "2.0 KB");
        assert_eq!(format_file_size(1_450_000), "1.4 MB");
        assert_eq!(format_file_size(2_147_483_648), "2.0 GB");
    }

    #[test]
    fn staged_attachment_from_path_classifies_images_and_files() {
        let img = StagedAttachment::from_path(PathBuf::from("/tmp/screenshot.PNG"));
        assert_eq!(img, StagedAttachment::Image(PathBuf::from("/tmp/screenshot.PNG")));
        assert_eq!(img.path(), Path::new("/tmp/screenshot.PNG"));

        let pdf = StagedAttachment::from_path(PathBuf::from("/tmp/report.pdf"));
        assert_eq!(pdf, StagedAttachment::File(PathBuf::from("/tmp/report.pdf")));
        assert_eq!(pdf.path(), Path::new("/tmp/report.pdf"));

        let zip = StagedAttachment::from_path(PathBuf::from("/tmp/archive.zip"));
        assert_eq!(zip, StagedAttachment::File(PathBuf::from("/tmp/archive.zip")));
        assert_eq!(zip.path(), Path::new("/tmp/archive.zip"));
    }

    #[test]
    fn image_fit_to_original_size_does_not_collapse_when_available_height_is_zero() {
        let size = Image::new("file:///tmp/test.png")
            .fit_to_original_size(1.0)
            .max_width(260.0)
            .max_height(260.0)
            .calc_size(vec2(500.0, 0.0), Some(vec2(435.0, 282.0)));

        assert!(
            size.y > 100.0,
            "expected positive image height > 100.0 even when available_size.y == 0.0, got {size:?}"
        );
        assert!(
            (size.x - 260.0).abs() < 0.01,
            "expected image width clamped to 260.0, got {size:?}"
        );
    }

    #[test]
    fn find_in_chat_matches_supports_thai_english_flex_file_location_and_contact() {
        let mut m0 = mk_msg("0", "u_a", false, 1000);
        m0.content = MessageContent::Text("สวัสดีครับ ทีม Rust Desktop".to_string());

        let mut m1 = mk_msg("1", "u_b", true, 2000);
        m1.content = MessageContent::Flex {
            alt_text: "ใบเสร็จรับเงิน".to_string(),
            flex_json: r#"{"type":"bubble","body":{"type":"box","layout":"vertical","contents":[{"type":"text","text":"Invoice #2026 Rust"}]}}"#.to_string(),
        };

        let mut m2 = mk_msg("2", "u_a", false, 3000);
        m2.content = MessageContent::File {
            message_id: "f_1".to_string(),
            file_name: "Rust_Guide_ไทย.pdf".to_string(),
            file_size: 4096,
            local_path: None,
        };

        let mut m3 = mk_msg("3", "u_a", false, 4000);
        m3.content = MessageContent::Location {
            title: "สยามพารากอน".to_string(),
            address: "Pathum Wan, Bangkok".to_string(),
            latitude: 13.7466,
            longitude: 100.5347,
        };

        let mut m4 = mk_msg("4", "u_a", false, 5000);
        m4.content = MessageContent::Contact {
            mid: "u_somchai".to_string(),
            display_name: "สมชาย ใจดี".to_string(),
        };

        let messages = vec![m0, m1, m2, m3, m4];

        assert!(find_in_chat_matches(&messages, "   ").is_empty());
        assert_eq!(find_in_chat_matches(&messages, "rust"), vec![0, 1, 2]);
        assert_eq!(find_in_chat_matches(&messages, "สวัสดี"), vec![0]);
        assert_eq!(find_in_chat_matches(&messages, "invoice"), vec![1]);
        assert_eq!(find_in_chat_matches(&messages, "ใบเสร็จ"), vec![1]);
        assert_eq!(find_in_chat_matches(&messages, "guide_ไทย"), vec![2]);
        assert_eq!(find_in_chat_matches(&messages, "BANGKOK"), vec![3]);
        assert_eq!(find_in_chat_matches(&messages, "สมชาย"), vec![4]);
    }

    #[test]
    fn chat_view_state_tracks_scrolled_up_unread_counter_and_resets() {
        let mut vs = ChatViewState::default();
        assert!(!vs.is_scrolled_up);
        assert_eq!(vs.unread_while_scrolled_up, 0);

        // At bottom: incoming message does not increment unread_while_scrolled_up.
        assert!(!vs.on_message_received(false));
        assert_eq!(vs.unread_while_scrolled_up, 0);

        // Scroll up past 110px threshold with max_offset > 40px.
        vs.record_scroll_position(500.0, 200.0);
        assert!(vs.is_scrolled_up);

        // Incoming messages while scrolled up increment unread_while_scrolled_up.
        assert!(!vs.on_message_received(false));
        assert!(!vs.on_message_received(false));
        assert_eq!(vs.unread_while_scrolled_up, 2);

        // Outgoing message forces jump to bottom and resets scrolled-up state.
        assert!(vs.on_message_received(true));
        assert!(!vs.is_scrolled_up);
        assert_eq!(vs.unread_while_scrolled_up, 0);
        assert!(vs.jump_to_bottom_requested);

        // Scroll up again, accumulate 1 unread, then scroll back near bottom -> clears unread.
        vs.record_scroll_position(600.0, 100.0);
        assert!(vs.is_scrolled_up);
        vs.on_message_received(false);
        assert_eq!(vs.unread_while_scrolled_up, 1);

        vs.record_scroll_position(600.0, 560.0);
        assert!(!vs.is_scrolled_up);
        assert_eq!(vs.unread_while_scrolled_up, 0);
        assert!(!vs.jump_to_bottom_requested);
    }

    #[test]
    fn preview_zoom_clamps_and_png_validation_works() {
        assert!((clamp_preview_zoom(0.1) - 0.5).abs() < f32::EPSILON);
        assert!((clamp_preview_zoom(0.5) - 0.5).abs() < f32::EPSILON);
        assert!((clamp_preview_zoom(1.25) - 1.25).abs() < f32::EPSILON);
        assert!((clamp_preview_zoom(3.0) - 3.0).abs() < f32::EPSILON);
        assert!((clamp_preview_zoom(5.5) - 3.0).abs() < f32::EPSILON);

        let mut preview = ImagePreviewState::default();
        assert!(preview.path.is_none());
        assert!((preview.zoom - 1.0).abs() < f32::EPSILON);

        preview.open(PathBuf::from("/tmp/sample.png"));
        assert_eq!(preview.path, Some(PathBuf::from("/tmp/sample.png")));
        preview.zoom = clamp_preview_zoom(2.0);
        assert!((preview.zoom - 2.0).abs() < f32::EPSILON);

        preview.open(PathBuf::from("/tmp/other.png"));
        assert!((preview.zoom - 1.0).abs() < f32::EPSILON);

        preview.close();
        assert!(preview.path.is_none());
        assert!((preview.zoom - 1.0).abs() < f32::EPSILON);

        assert!(!is_valid_png_bytes(b""));
        assert!(!is_valid_png_bytes(b"\x89PNG\r\n\x1a\n"));
        assert!(!is_valid_png_bytes(b"JPEGDATA123456"));
        assert!(is_valid_png_bytes(b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR"));
    }

    fn assert_composer_flow(dark_mode: bool) {
        let ctx = Context::default();
        let screen_rect = Rect::from_min_size(pos2(0.0, 0.0), vec2(900.0, 700.0));
        let chat = ChatSummary {
            chat_mid: "c_1".to_string(),
            name: "Test Chat".to_string(),
            chat_type: ChatType::User,
            avatar_url: None,
            avatar_local_path: None,
            last_message_preview: String::new(),
            last_message_at: 0,
            unread_count: 0,
            is_e2ee_enabled: true,
        };
        let editor_id = Id::new(("chat_composer_input", &chat.chat_mid));
        let palette = LinePalette::for_theme(dark_mode);
        let mut view_state = ChatViewState::default();
        let mut emoji_cache = ColorEmojiCache::default();
        let mut selected_sticker_pack = 0usize;
        let sticker_paths = HashMap::new();
        let mut prefetched_stickers = HashSet::new();
        let mut draft = String::new();
        let mut staged_attachment = None;
        let mut sticker_picker_open = false;
        let mut preview_image = ImagePreviewState::default();
        let images_dir = PathBuf::from("/tmp");
        let (file_picker_tx, _file_picker_rx) = std::sync::mpsc::channel();
        let mut emitted_cmds: Vec<UiCommand> = Vec::new();

        let mut run_frame = |draft: &mut String,
                             emitted_cmds: &mut Vec<UiCommand>,
                             events: Vec<egui::Event>,
                             modifiers: Modifiers|
         -> (egui::FullOutput, Option<Rect>) {
            let raw_input = egui::RawInput {
                screen_rect: Some(screen_rect),
                events,
                modifiers,
                ..Default::default()
            };
            let mut recorded_editor_rect = None;
            let output = ctx.run(raw_input, |ctx| {
                ctx.input_mut(|i| crate::ui::normalize_ime_commit_events(&mut i.events));
                CentralPanel::default()
                    .frame(Frame::NONE)
                    .show(ctx, |ui| {
                        let mut on_cmd = |cmd: UiCommand| emitted_cmds.push(cmd);
                        let mut on_toast = |_msg: String, _kind: ToastKind| {};
                        render_chat_view(
                            ui,
                            Some(&chat),
                            &[],
                            ChatDensity::Comfortable,
                            false,
                            false,
                            &mut view_state,
                            &[],
                            &mut selected_sticker_pack,
                            &sticker_paths,
                            &mut prefetched_stickers,
                            &palette,
                            &mut emoji_cache,
                            draft,
                            &mut staged_attachment,
                            &mut sticker_picker_open,
                            &mut preview_image,
                            &images_dir,
                            false,
                            &file_picker_tx,
                            &mut on_cmd,
                            &mut on_toast,
                        );
                    });
                recorded_editor_rect = ctx.read_response(editor_id).map(|r| r.rect);
            });
            (output, recorded_editor_rect)
        };

        // 1-2. Warmup frames to settle layout, then verify editor rect is inside viewport.
        let _ = run_frame(&mut draft, &mut emitted_cmds, Vec::new(), Modifiers::NONE);
        let (_, editor_rect) =
            run_frame(&mut draft, &mut emitted_cmds, Vec::new(), Modifiers::NONE);
        let editor_rect = editor_rect.expect("composer TextEdit response should be recorded");
        assert!(
            editor_rect.top() >= 600.0 && editor_rect.bottom() <= 700.0,
            "expected composer TextEdit strictly inside bottom viewport [600, 700], got {editor_rect:?}"
        );
        assert!(
            editor_rect.height() >= 20.0 && editor_rect.width() >= 100.0,
            "expected positive composer TextEdit size >= 100x20, got {editor_rect:?}"
        );
        let single_line_h = editor_rect.height();

        // 3. Click center of editor_rect and verify focus + Wayland/Linux IME activation.
        let click_pos = editor_rect.center();
        let _ = run_frame(
            &mut draft,
            &mut emitted_cmds,
            vec![
                egui::Event::PointerMoved(click_pos),
                egui::Event::PointerButton {
                    pos: click_pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: Modifiers::NONE,
                },
            ],
            Modifiers::NONE,
        );
        let (click_release_output, _) = run_frame(
            &mut draft,
            &mut emitted_cmds,
            vec![egui::Event::PointerButton {
                pos: click_pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: Modifiers::NONE,
            }],
            Modifiers::NONE,
        );
        assert!(
            ctx.memory(|m| m.has_focus(editor_id)),
            "clicking composer TextEdit must grant keyboard focus"
        );
        assert!(
            click_release_output.platform_output.ime.is_some(),
            "focused composer TextEdit must emit PlatformOutput.ime for Wayland/Linux IME"
        );

        // 4. Type English text + Wayland Thai IME commit sequence for "สวัสดี".
        let _ = run_frame(
            &mut draft,
            &mut emitted_cmds,
            vec![egui::Event::Text("Hello ".to_string())],
            Modifiers::NONE,
        );
        for ch in ["ส", "ว", "\u{0e31}", "ส", "ด", "\u{0e35}"] {
            let _ = run_frame(
                &mut draft,
                &mut emitted_cmds,
                vec![
                    egui::Event::Ime(egui::ImeEvent::Disabled),
                    egui::Event::Ime(egui::ImeEvent::Commit(ch.to_string())),
                    egui::Event::Ime(egui::ImeEvent::Disabled),
                ],
                Modifiers::NONE,
            );
        }
        assert_eq!(draft, "Hello สวัสดี");

        // 5. Press Shift+Enter and type second line; verify multiline growth stays in viewport.
        let _ = run_frame(
            &mut draft,
            &mut emitted_cmds,
            vec![
                egui::Event::Key {
                    key: Key::Enter,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: Modifiers::SHIFT,
                },
                egui::Event::Text("บรรทัด 2".to_string()),
            ],
            Modifiers::SHIFT,
        );
        assert_eq!(draft, "Hello สวัสดี\nบรรทัด 2");

        let (_, multiline_rect) =
            run_frame(&mut draft, &mut emitted_cmds, Vec::new(), Modifiers::NONE);
        let multiline_rect =
            multiline_rect.expect("composer TextEdit response after multiline");
        assert!(
            multiline_rect.height() > single_line_h,
            "expected multiline composer height ({}) > single-line height ({})",
            multiline_rect.height(),
            single_line_h
        );
        assert!(
            multiline_rect.bottom() <= 700.0,
            "expected multiline composer bottom <= 700.0, got {multiline_rect:?}"
        );

        // 6. Press plain Enter to send; verify SendText command, cleared draft, and height shrink.
        let _ = run_frame(
            &mut draft,
            &mut emitted_cmds,
            vec![egui::Event::Key {
                key: Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::NONE,
            }],
            Modifiers::NONE,
        );
        assert_eq!(emitted_cmds.len(), 1);
        match &emitted_cmds[0] {
            UiCommand::SendText { chat_mid, text } => {
                assert_eq!(chat_mid, "c_1");
                assert_eq!(text, "Hello สวัสดี\nบรรทัด 2");
            }
            other => panic!("expected UiCommand::SendText, got {other:?}"),
        }
        assert!(draft.is_empty());

        let (_, reset_rect) =
            run_frame(&mut draft, &mut emitted_cmds, Vec::new(), Modifiers::NONE);
        let reset_rect = reset_rect.expect("composer TextEdit response after send");
        assert!(
            (reset_rect.height() - single_line_h).abs() < 1.0,
            "expected composer height to shrink back to single-line ({single_line_h}), got {}",
            reset_rect.height()
        );
    }

    #[test]
    fn composer_text_edit_is_visible_clickable_and_accepts_typing_and_multiline() {
        assert_composer_flow(false);
        assert_composer_flow(true);
    }
}
