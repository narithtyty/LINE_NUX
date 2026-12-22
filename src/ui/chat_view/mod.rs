mod bubble;
mod composer;
mod info_panel;
mod preview;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

use chrono::{Datelike, Local, NaiveDate, TimeZone};
use egui::{
    pos2, vec2, Align, Area, Button, CentralPanel, Color32, Context, CornerRadius, CursorIcon,
    FontId, Frame, Id, Key, Label, LayerId, Layout, Margin, Modifiers, Order, PopupCloseBehavior,
    Rect, RichText, ScrollArea, Sense, Shape, Stroke, TextEdit, TopBottomPanel, Ui,
};
use tracing::warn;

use crate::domain::{
    extract_flex_plain_text, ChatAnnouncement, ChatMessage, ChatSummary, ChatType, MessageContent,
    ReadReceipt, StickerPack, UiCommand,
};
use crate::ui::emoji::ColorEmojiCache;
use crate::ui::icons::{self, IconKind};
use crate::ui::tab_bar::TabBarAction;
use crate::ui::theme::{ChatDensity, LinePalette};
use crate::ui::{sticker_picker, ToastKind};

pub use bubble::{split_text_and_urls, TextSegment};
pub use preview::{
    clamp_preview_zoom, is_supported_image_path, is_valid_png_bytes, render_image_preview_modal,
    ImagePreviewState,
};

const GROUPING_WINDOW_MS: i64 = 180_000;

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

pub(crate) fn open_local_file(path: &Path, on_toast: &mut dyn FnMut(String, ToastKind)) {
    let opener = crate::media::system_open_command();
    if let Err(err) = Command::new(opener).arg(path).spawn() {
        warn!("Failed to launch {opener} for {}: {err}", path.display());
        on_toast(format!("เปิดไฟล์ไม่สำเร็จ: {err}"), ToastKind::Error);
    }
}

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

/// Per-chat transient conversation view state (in-chat search, info drawer, emoji picker,
/// reply/reaction/unsend interaction state, and scroll position).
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
    pub reply_target_id: Option<String>,
    pub jump_to_message_id: Option<String>,
    pub highlight_message: Option<(String, Instant)>,
    pub reaction_picker_msg_id: Option<String>,
    pub confirm_unsend_msg_id: Option<String>,
    pub announcements_expanded: bool,
    pub requested_media_keys: HashSet<String>,
    pub mention_selected_idx: usize,
    pub mention_dismissed: bool,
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
            if msg.is_unsent {
                return None;
            }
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
    read_receipts: &[ReadReceipt],
    announcements: &[ChatAnnouncement],
    my_mid: Option<&str>,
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
    staged_attachments: &mut Vec<StagedAttachment>,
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

    // Clean Esc handling for standalone chat view interactions (unsend confirm -> reaction picker -> reply bar)
    if (view_state.confirm_unsend_msg_id.is_some()
        || view_state.reaction_picker_msg_id.is_some()
        || view_state.reply_target_id.is_some())
        && ui
            .ctx()
            .input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape))
        && view_state.confirm_unsend_msg_id.take().is_none()
        && view_state.reaction_picker_msg_id.take().is_none()
    {
        view_state.reply_target_id = None;
    }

    // Expire or animate jump-to-quote highlight ring smoothly
    if let Some((_, since)) = &view_state.highlight_message {
        if since.elapsed() >= Duration::from_millis(1800) {
            view_state.highlight_message = None;
        } else {
            ui.ctx().request_repaint_after(Duration::from_millis(60));
        }
    }

    // Handle dropped files onto the active chat window (supports multiple images/files)
    let dropped_files = ui.ctx().input(|i| i.raw.dropped_files.clone());
    if !dropped_files.is_empty() {
        let paths: Vec<PathBuf> = dropped_files
            .iter()
            .filter_map(|f| f.path.clone())
            .collect();
        if !paths.is_empty() {
            for path in paths {
                let attachment = StagedAttachment::from_path(path);
                if !staged_attachments.contains(&attachment) {
                    staged_attachments.push(attachment);
                }
            }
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

    // 1a. Pinned Chat Announcement Banner
    if !announcements.is_empty() {
        TopBottomPanel::top("chat_announcement_banner")
            .frame(
                Frame::new()
                    .fill(palette.surface_subtle)
                    .inner_margin(Margin::symmetric(14, 7)),
            )
            .show_inside(ui, |ui| {
                let banner_rect = ui.max_rect().expand2(vec2(14.0, 7.0));
                let visible_count = if view_state.announcements_expanded {
                    announcements.len()
                } else {
                    1
                };
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 4.0;
                    for (idx, ann) in announcements.iter().take(visible_count).enumerate() {
                        let clean_text = ann.text.replace(['\r', '\n'], " ");
                        let display_text = if clean_text.trim().is_empty() {
                            "ประกาศในห้องแชท"
                        } else {
                            clean_text.trim()
                        };
                        ui.horizontal(|ui| {
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                ui.spacing_mut().item_spacing.x = 4.0;
                                if icons::icon_button(
                                    ui,
                                    IconKind::Close,
                                    22.0,
                                    11.0,
                                    "ลบประกาศนี้",
                                    false,
                                    palette,
                                )
                                .clicked()
                                {
                                    on_cmd(UiCommand::RemoveAnnouncement {
                                        chat_mid: chat.chat_mid.clone(),
                                        announcement_seq: ann.seq,
                                    });
                                }

                                if idx == 0 && announcements.len() > 1 {
                                    let toggle_label = if view_state.announcements_expanded {
                                        "ซ่อน".to_string()
                                    } else {
                                        format!("+{}", announcements.len() - 1)
                                    };
                                    if ui
                                        .add(
                                            Button::new(
                                                RichText::new(toggle_label)
                                                    .size(11.0)
                                                    .strong()
                                                    .color(palette.accent),
                                            )
                                            .fill(palette.card_bg)
                                            .stroke(Stroke::new(1.0_f32, palette.border))
                                            .corner_radius(CornerRadius::same(6)),
                                        )
                                        .on_hover_cursor(CursorIcon::PointingHand)
                                        .clicked()
                                    {
                                        view_state.announcements_expanded =
                                            !view_state.announcements_expanded;
                                    }
                                }

                                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                                    ui.spacing_mut().item_spacing.x = 8.0;
                                    let (icon_rect, _) =
                                        ui.allocate_exact_size(vec2(15.0, 15.0), Sense::hover());
                                    icons::paint_icon(
                                        ui.painter(),
                                        icon_rect,
                                        IconKind::Megaphone,
                                        palette.accent,
                                        1.5,
                                    );
                                    let sense = if ann.message_id.is_some() {
                                        Sense::click()
                                    } else {
                                        Sense::hover()
                                    };
                                    let mut label_resp = ui.add(
                                        Label::new(
                                            RichText::new(display_text)
                                                .size(12.5)
                                                .color(palette.primary_text),
                                        )
                                        .truncate()
                                        .sense(sense),
                                    );
                                    if let Some(ref msg_id) = ann.message_id {
                                        label_resp = label_resp
                                            .on_hover_cursor(CursorIcon::PointingHand)
                                            .on_hover_text("คลิกเพื่อไปยังข้อความที่ประกาศ");
                                        if label_resp.clicked() {
                                            view_state.jump_to_message_id = Some(msg_id.clone());
                                            view_state.highlight_message =
                                                Some((msg_id.clone(), Instant::now()));
                                            ui.ctx().request_repaint();
                                        }
                                    }
                                });
                            });
                        });
                    }
                });

                ui.painter().hline(
                    banner_rect.x_range(),
                    banner_rect.max.y - 0.5,
                    Stroke::new(1.0_f32, palette.border),
                );
            });
    }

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
        if let Some(info_action) = info_panel::render_info_panel(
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
    let mention_candidates = composer::collect_mention_candidates(chat, messages, my_mid);
    let editor_id = composer::render_composer_panel(
        ui,
        chat,
        view_state,
        palette,
        draft,
        &mention_candidates,
        staged_attachments,
        sticker_picker_open,
        images_dir,
        file_picker_tx,
        on_cmd,
    );

    // 2a-reply. Reply Preview Bar directly above the composer when replying to a message
    composer::render_reply_preview_bar(ui, messages, view_state, palette);

    // 2b. Staged Attachment Strip directly above the composer
    composer::render_staged_attachment_strip(
        ui,
        &chat.chat_mid,
        staged_attachments,
        palette,
        on_cmd,
    );

    // 2c. Docked Emoji Quick Picker stacked above staged strip / composer
    if view_state.emoji_picker_open {
        composer::render_emoji_picker_drawer(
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
    let jump_target_id = view_state.jump_to_message_id.take();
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
                && scroll_to_match_idx.is_none()
                && jump_target_id.is_none();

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

                        let row_rect = bubble::render_message_row(
                            ui,
                            msg,
                            chat.chat_type,
                            messages,
                            read_receipts,
                            my_mid,
                            editor_id,
                            view_state,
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

                        if scroll_to_match_idx == Some(idx)
                            || jump_target_id.as_deref() == Some(msg.id.as_str())
                        {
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
                        && jump_target_id.is_none()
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

#[cfg(test)]
mod tests {
    use super::*;
    use egui::Image;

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
            reply_to_message_id: None,
            is_unsent: false,
            reactions: Vec::new(),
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
            is_muted: false,
            is_favorite: false,
        };
        let editor_id = Id::new(("chat_composer_input", &chat.chat_mid));
        let palette = LinePalette::for_theme(dark_mode);
        let mut view_state = ChatViewState::default();
        let mut emoji_cache = ColorEmojiCache::default();
        let mut selected_sticker_pack = 0usize;
        let sticker_paths = HashMap::new();
        let mut prefetched_stickers = HashSet::new();
        let mut draft = String::new();
        let mut staged_attachments: Vec<StagedAttachment> = Vec::new();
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
                            &[],
                            &[],
                            Some("u_me"),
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
                            &mut staged_attachments,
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
            UiCommand::SendText {
                chat_mid,
                text,
                reply_to_message_id,
                mentions,
            } => {
                assert_eq!(chat_mid, "c_1");
                assert_eq!(text, "Hello สวัสดี\nบรรทัด 2");
                assert_eq!(*reply_to_message_id, None);
                assert!(mentions.is_empty());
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

    #[test]
    fn mention_popup_geometry_inside_full_chat_view() {
        let ctx = Context::default();
        ctx.set_pixels_per_point(2.0);
        let screen_rect = Rect::from_min_size(pos2(0.0, 0.0), vec2(1120.0, 740.0));
        let chat = ChatSummary {
            chat_mid: "c_group".to_string(),
            name: "Group".to_string(),
            chat_type: ChatType::Group,
            avatar_url: None,
            avatar_local_path: None,
            last_message_preview: String::new(),
            last_message_at: 0,
            unread_count: 0,
            is_e2ee_enabled: false,
            is_muted: false,
            is_favorite: false,
        };
        let messages: Vec<ChatMessage> = [
            ("u_andaman", "Andaman Maurel"),
            ("u_tongpol", "Tongpol Tan VRB"),
            ("u_ang", "Ang"),
            ("u_woranit", "Woranit"),
            ("u_more", "More Member"),
        ]
        .into_iter()
        .enumerate()
        .map(|(idx, (mid, name))| ChatMessage {
            id: format!("m{idx}"),
            chat_mid: chat.chat_mid.clone(),
            sender_mid: mid.to_string(),
            sender_name: Some(name.to_string()),
            is_outgoing: false,
            content: MessageContent::Text("hello".to_string()),
            created_at: 1_700_000_000_000 + idx as i64 * 1000,
            is_e2ee: false,
            reply_to_message_id: None,
            is_unsent: false,
            reactions: Vec::new(),
        })
        .collect();
        let palette = LinePalette::for_theme(true);
        let mut view_state = ChatViewState::default();
        let mut emoji_cache = ColorEmojiCache::default();
        let mut selected_sticker_pack = 0usize;
        let sticker_paths = HashMap::new();
        let mut prefetched_stickers = HashSet::new();
        let mut draft = "@".to_string();
        let mut staged_attachments: Vec<StagedAttachment> = Vec::new();
        let mut sticker_picker_open = false;
        let mut preview_image = ImagePreviewState::default();
        let images_dir = PathBuf::from("/tmp");
        let (file_picker_tx, _file_picker_rx) = std::sync::mpsc::channel();
        let mut texts: Vec<(String, egui::Pos2)> = Vec::new();
        let mut rects: Vec<Rect> = Vec::new();
        for _ in 0..3 {
            let raw_input = egui::RawInput {
                screen_rect: Some(screen_rect),
                ..Default::default()
            };
            let output = ctx.run(raw_input, |ctx| {
                CentralPanel::default()
                    .show(ctx, |ui| {
                        // Simulate the tab bar above the chat view in the real app.
                        let _ = ui.allocate_space(vec2(ui.available_width(), 40.0));
                        let mut on_cmd = |_cmd: UiCommand| {};
                        let mut on_toast = |_msg: String, _kind: ToastKind| {};
                        render_chat_view(
                            ui,
                            Some(&chat),
                            &messages,
                            &[],
                            &[],
                            Some("u_me"),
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
                            &mut draft,
                            &mut staged_attachments,
                            &mut sticker_picker_open,
                            &mut preview_image,
                            &images_dir,
                            false,
                            &file_picker_tx,
                            &mut on_cmd,
                            &mut on_toast,
                        );
                    });
            });
            texts.clear();
            rects.clear();
            for clipped in &output.shapes {
                match &clipped.shape {
                    egui::epaint::Shape::Text(ts) => {
                        texts.push((ts.galley.text().to_string(), ts.pos));
                    }
                    egui::epaint::Shape::Rect(rs) => rects.push(rs.rect),
                    _ => {}
                }
            }
        }
        for (t, p) in &texts {
            eprintln!("  text {p:?} {t:?}");
        }
        for r in &rects {
            eprintln!("  rect {r:?} size={:?}", r.size());
        }
        let (_, input_pos) = texts
            .iter()
            .find(|(t, _)| t == "@")
            .expect("composer input text");
        let (_, all_pos) = texts
            .iter()
            .find(|(t, _)| t.contains("@All"))
            .expect("mention popup row");
        assert!(
            input_pos.y - all_pos.y < 260.0,
            "popup too high: @All y={} composer input y={}",
            all_pos.y,
            input_pos.y
        );
    }
}
