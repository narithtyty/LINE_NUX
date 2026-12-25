use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use egui::{
    pos2, vec2, Align, Align2, Area, Button, Color32, CornerRadius, CursorIcon, FontId, Frame, Id,
    Image, Key, Label, Layout, Margin, Order, Pos2, Rect, RichText, Sense, Stroke, StrokeKind, Ui,
    UiBuilder, Vec2,
};
use tracing::warn;

use crate::domain::{
    aggregate_reactions, count_message_readers, extract_flex_plain_text, format_call_label,
    format_read_receipt_label, ChatMessage, ChatType, DownloadState, MediaKind, MessageContent,
    ReactionKind, ReadReceipt, UiCommand,
};
use crate::ui::chat_list::{avatar_color, initial_char};
use crate::ui::emoji::{self, ColorEmojiCache};
use crate::ui::icons::{self, IconKind};
use crate::ui::theme::{ChatDensity, LinePalette};
use crate::ui::{
    file_uri, flex_view, format_time_hm, is_rect_near_viewport, ToastKind,
    LAZY_IMAGE_PRELOAD_MARGIN_PX,
};

use super::{
    format_duration_ms, format_file_size, open_local_file, ChatViewState, ImagePreviewState,
};

const HIGHLIGHT_DURATION: Duration = Duration::from_millis(1800);
const HOVER_BTN_SIZE: f32 = 26.0;
const HOVER_BTN_SPACING: f32 = 2.0;
const HOVER_PILL_PAD_X: i8 = 3;
const HOVER_PILL_PAD_Y: i8 = 2;
const HOVER_ACTION_GAP: f32 = 6.0;
const REACTION_BAR_SIZE: Vec2 = vec2(200.0, 36.0);

fn compute_hover_actions_rect(
    body_rect: Rect,
    meta_rect: Option<Rect>,
    row_min_x: f32,
    row_max_x: f32,
    is_outgoing: bool,
    has_copy: bool,
) -> Rect {
    let button_count = if has_copy { 3 } else { 2 };
    let actions_w = button_count as f32 * HOVER_BTN_SIZE
        + (button_count - 1) as f32 * HOVER_BTN_SPACING
        + (HOVER_PILL_PAD_X as f32 * 2.0);
    let actions_h = HOVER_BTN_SIZE + (HOVER_PILL_PAD_Y as f32 * 2.0);
    let anchor_rect = meta_rect.map_or(body_rect, |m| body_rect.union(m));
    let ideal_x = if is_outgoing {
        anchor_rect.min.x - HOVER_ACTION_GAP - actions_w
    } else {
        anchor_rect.max.x + HOVER_ACTION_GAP
    };
    let max_x = (row_max_x - actions_w).max(row_min_x);
    let x = ideal_x.clamp(row_min_x, max_x);
    let y = if body_rect.height() >= actions_h {
        body_rect.max.y - actions_h
    } else {
        body_rect.center().y - actions_h * 0.5
    };
    Rect::from_min_size(pos2(x, y), vec2(actions_w, actions_h))
}

fn compute_reaction_bar_pos(
    body_rect: Rect,
    clip_rect: Rect,
    is_outgoing: bool,
    bar_size: Vec2,
) -> Pos2 {
    let min_y = clip_rect.min.y + 4.0;
    let max_y = (clip_rect.max.y - bar_size.y - 4.0).max(min_y);
    let above_y = body_rect.min.y - bar_size.y - 6.0;
    let below_y = body_rect.max.y + 6.0;
    let y = if above_y >= min_y {
        above_y
    } else {
        below_y.clamp(min_y, max_y)
    };
    let ideal_x = if is_outgoing {
        body_rect.max.x - bar_size.x
    } else {
        body_rect.min.x
    };
    let min_x = clip_rect.min.x + 6.0;
    let max_x = (clip_rect.max.x - bar_size.x - 6.0).max(min_x);
    let x = ideal_x.clamp(min_x, max_x);
    pos2(x, y)
}

/// A segment of message text distinguishing plain text from clickable HTTP(S) URLs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextSegment<'a> {
    Plain(&'a str),
    Url(&'a str),
}

fn find_next_http_scheme(s: &str) -> Option<usize> {
    match (s.find("https://"), s.find("http://")) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

fn is_url_stopper(c: char) -> bool {
    c.is_whitespace()
        || c.is_control()
        || matches!(c, '<' | '>' | '"' | '`' | '「' | '」' | '《' | '》')
        || ('\u{0E00}'..='\u{0E7F}').contains(&c)
}

fn push_plain<'a>(segments: &mut Vec<TextSegment<'a>>, text: &'a str, start: usize, end: usize) {
    if start >= end {
        return;
    }
    let slice = &text[start..end];
    if let Some(TextSegment::Plain(prev)) = segments.last_mut() {
        // Merge contiguous slices from the same `text` buffer.
        let prev_start = prev.as_ptr() as usize - text.as_ptr() as usize;
        let prev_end = prev_start + prev.len();
        if prev_end == start {
            *prev = &text[prev_start..end];
            return;
        }
    }
    segments.push(TextSegment::Plain(slice));
}

/// Split `text` into [`TextSegment::Plain`] and validated [`TextSegment::Url`] spans.
///
/// Recognizes `http://` and `https://` URLs anywhere in text (including adjacent to Thai text),
/// trims unbalanced trailing punctuation while keeping balanced Wikipedia-style parentheses,
/// and validates every URL candidate with [`flex_view::is_safe_http_url`].
pub fn split_text_and_urls(text: &str) -> Vec<TextSegment<'_>> {
    if text.is_empty() {
        return Vec::new();
    }

    let mut segments: Vec<TextSegment<'_>> = Vec::new();
    let mut plain_start = 0usize;
    let mut cursor = 0usize;

    while cursor < text.len() {
        let Some(rel_start) = find_next_http_scheme(&text[cursor..]) else {
            break;
        };
        let start = cursor + rel_start;

        // Avoid matching mid-ASCII-word tokens like `foohttp://example.com`,
        // while allowing Thai/non-ASCII text directly before a URL.
        let prev_is_ascii_alnum = text[..start]
            .chars()
            .next_back()
            .is_some_and(|c| c.is_ascii_alphanumeric());

        let scheme_len = if text[start..].starts_with("https://") {
            "https://".len()
        } else {
            "http://".len()
        };

        if prev_is_ascii_alnum {
            cursor = start + scheme_len;
            continue;
        }

        let raw_end = text[start..]
            .find(is_url_stopper)
            .map(|rel| start + rel)
            .unwrap_or(text.len());

        let mut url_end = raw_end;
        while url_end > start + scheme_len {
            let slice = &text[start..url_end];
            let Some(last) = slice.chars().next_back() else {
                break;
            };
            let should_trim = match last {
                '.' | ',' | ';' | ':' | '!' | '?' | '"' | '\'' | '>' | '」' | '》' => true,
                ')' => slice.matches(')').count() > slice.matches('(').count(),
                ']' => slice.matches(']').count() > slice.matches('[').count(),
                '}' => slice.matches('}').count() > slice.matches('{').count(),
                _ => false,
            };
            if should_trim {
                url_end -= last.len_utf8();
            } else {
                break;
            }
        }

        let candidate = &text[start..url_end];
        let host_part = &candidate[scheme_len..];
        let has_valid_host_start = host_part
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric());

        if has_valid_host_start && flex_view::is_safe_http_url(candidate) {
            push_plain(&mut segments, text, plain_start, start);
            segments.push(TextSegment::Url(candidate));
            plain_start = url_end;
            cursor = url_end;
        } else {
            cursor = start + scheme_len;
        }
    }

    push_plain(&mut segments, text, plain_start, text.len());
    segments
}

fn first_url_in_text(text: &str) -> Option<&str> {
    split_text_and_urls(text).into_iter().find_map(|seg| match seg {
        TextSegment::Url(url) => Some(url),
        TextSegment::Plain(_) => None,
    })
}

fn local_media_path_of(content: &MessageContent) -> Option<&Path> {
    match content {
        MessageContent::Image {
            local_path: Some(p),
            ..
        }
        | MessageContent::Video {
            local_path: Some(p),
            ..
        }
        | MessageContent::Audio {
            local_path: Some(p),
            ..
        }
        | MessageContent::File {
            local_path: Some(p),
            ..
        } if crate::media::is_non_empty_file(p) => Some(p.as_path()),
        _ => None,
    }
}

fn current_my_reaction(msg: &ChatMessage, my_mid: Option<&str>) -> Option<ReactionKind> {
    let me = my_mid?;
    msg.reactions
        .iter()
        .find(|r| r.reactor_mid == me)
        .map(|r| r.kind)
}

#[allow(clippy::too_many_arguments)]
fn render_media_action_buttons(
    ui: &mut Ui,
    media_id: &str,
    kind: MediaKind,
    suggested_filename: Option<&str>,
    local_path: Option<&Path>,
    open_label: &str,
    download_label: &str,
    download_states: &HashMap<String, DownloadState>,
    palette: &LinePalette,
    on_cmd: &mut dyn FnMut(UiCommand),
    on_toast: &mut dyn FnMut(String, ToastKind),
) {
    if let Some(state) = download_states.get(media_id).filter(|s| s.active()) {
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(6.0, 4.0);
            ui.spinner();
            let status_text = match state {
                DownloadState::Queued => "รอคิว...",
                DownloadState::Downloading => "กำลังดาวน์โหลด...",
                DownloadState::Saving => "กำลังบันทึก...",
                _ => "กำลังดำเนินการ...",
            };
            ui.label(RichText::new(status_text).small().color(palette.muted_text));
            if matches!(state, DownloadState::Queued | DownloadState::Downloading) {
                let cancel_btn = Button::new(
                    RichText::new("ยกเลิก")
                        .small()
                        .color(palette.primary_text),
                )
                .fill(palette.surface_subtle)
                .stroke(Stroke::new(1.0_f32, palette.border))
                .corner_radius(CornerRadius::same(8));
                if ui.add(cancel_btn).clicked() {
                    on_cmd(UiCommand::CancelDownload(media_id.to_string()));
                }
            }
        });
        return;
    }

    if let Some(path) = local_path.filter(|p| crate::media::is_non_empty_file(p)) {
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(6.0, 4.0);
            let open_btn = Button::new(
                RichText::new(open_label)
                    .strong()
                    .color(palette.on_accent),
            )
            .fill(palette.accent)
            .corner_radius(CornerRadius::same(8));
            if ui.add(open_btn).clicked() {
                open_local_file(path, on_toast);
            }
            let save_btn = Button::new(
                RichText::new("บันทึกเป็น…").color(palette.primary_text),
            )
            .fill(palette.surface_subtle)
            .stroke(Stroke::new(1.0_f32, palette.border))
            .corner_radius(CornerRadius::same(8));
            if ui.add(save_btn).clicked() {
                on_cmd(UiCommand::SaveMediaAs {
                    message_id: media_id.to_string(),
                    kind,
                    suggested_filename: suggested_filename.map(str::to_string),
                    cached_path: Some(path.to_path_buf()),
                });
            }
        });
    } else {
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(6.0, 4.0);
            let dl_btn = Button::new(
                RichText::new(download_label).color(palette.primary_text),
            )
            .fill(palette.surface_subtle)
            .stroke(Stroke::new(1.0_f32, palette.border))
            .corner_radius(CornerRadius::same(8));
            if ui.add(dl_btn).clicked() {
                on_cmd(UiCommand::DownloadMedia {
                    message_id: media_id.to_string(),
                    kind,
                    suggested_filename: suggested_filename.map(str::to_string),
                    open_after: true,
                });
            }
            let save_btn = Button::new(
                RichText::new("บันทึกเป็น…").color(palette.primary_text),
            )
            .fill(palette.surface_subtle)
            .stroke(Stroke::new(1.0_f32, palette.border))
            .corner_radius(CornerRadius::same(8));
            if ui.add(save_btn).clicked() {
                on_cmd(UiCommand::SaveMediaAs {
                    message_id: media_id.to_string(),
                    kind,
                    suggested_filename: suggested_filename.map(str::to_string),
                    cached_path: None,
                });
            }
        });
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn render_message_row(
    ui: &mut Ui,
    msg: &ChatMessage,
    chat_type: ChatType,
    all_messages: &[ChatMessage],
    read_receipts: &[ReadReceipt],
    my_mid: Option<&str>,
    editor_id: Id,
    view_state: &mut ChatViewState,
    chat_density: ChatDensity,
    grouped_with_next: bool,
    show_sender: bool,
    show_meta: bool,
    is_search_match: bool,
    is_focused_match: bool,
    max_bubble_w: f32,
    sticker_paths: &HashMap<String, PathBuf>,
    download_states: &HashMap<String, DownloadState>,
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
        let row_avail_w = ui.available_width().max(120.0);
        let font_id = egui::TextStyle::Small.resolve(ui.style());
        let wrap_w = (max_bubble_w - 24.0).max(60.0);
        let galley = ui
            .painter()
            .layout(label.to_string(), font_id, palette.muted_text, wrap_w);
        let pill_size = galley.size() + vec2(24.0, 8.0);
        let (row_rect, _) =
            ui.allocate_exact_size(vec2(row_avail_w, pill_size.y), Sense::hover());
        let pill_rect = Rect::from_center_size(row_rect.center(), pill_size);
        ui.painter()
            .rect_filled(pill_rect, CornerRadius::same(12), palette.date_pill_bg);
        ui.painter().galley(
            pill_rect.center() - galley.size() * 0.5,
            galley,
            palette.muted_text,
        );
        return row_rect;
    }

    let row_avail_w = ui.available_width().max(120.0);

    if msg.is_unsent {
        let label = if msg.is_outgoing {
            "คุณยกเลิกข้อความแล้ว"
        } else {
            "ยกเลิกข้อความแล้ว"
        };
        let row_resp = ui.allocate_ui_with_layout(
            vec2(row_avail_w, 0.0),
            Layout::top_down(Align::Min),
            |ui| {
                ui.set_max_width(row_avail_w);
                if msg.is_outgoing {
                    ui.allocate_ui_with_layout(
                        vec2(row_avail_w, 0.0),
                        Layout::right_to_left(Align::Min),
                        |ui| {
                            let unsent_rect = Frame::new()
                                .fill(palette.surface_subtle)
                                .stroke(Stroke::new(1.0_f32, palette.border))
                                .corner_radius(CornerRadius::same(14))
                                .inner_margin(Margin::symmetric(12, 7))
                                .show(ui, |ui| {
                                    ui.label(
                                        RichText::new(label)
                                            .small()
                                            .italics()
                                            .color(palette.muted_text),
                                    );
                                })
                                .response
                                .rect;
                            if show_meta {
                                let _ = render_message_meta(
                                    ui,
                                    msg,
                                    chat_type,
                                    all_messages,
                                    read_receipts,
                                    my_mid,
                                    palette,
                                    Align::Max,
                                    unsent_rect.height(),
                                );
                            }
                        },
                    );
                } else {
                    ui.vertical(|ui| {
                        ui.set_max_width(row_avail_w);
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
                        ui.allocate_ui_with_layout(
                            vec2(row_avail_w, 0.0),
                            Layout::left_to_right(Align::Min),
                            |ui| {
                                let unsent_rect = Frame::new()
                                    .fill(palette.surface_subtle)
                                    .stroke(Stroke::new(1.0_f32, palette.border))
                                    .corner_radius(CornerRadius::same(14))
                                    .inner_margin(Margin::symmetric(12, 7))
                                    .show(ui, |ui| {
                                        ui.label(
                                            RichText::new(label)
                                                .small()
                                                .italics()
                                                .color(palette.muted_text),
                                        );
                                    })
                                    .response
                                    .rect;
                                if show_meta {
                                    let _ = render_message_meta(
                                        ui,
                                        msg,
                                        chat_type,
                                        all_messages,
                                        read_receipts,
                                        my_mid,
                                        palette,
                                        Align::Min,
                                        unsent_rect.height(),
                                    );
                                }
                            },
                        );
                    });
                }
            },
        );
        return row_resp.response.rect;
    }

    let row_id = ui.make_persistent_id(("msg_row_rect", &msg.id));
    let row_min_x = ui.cursor().min.x;
    let row_max_x = row_min_x + row_avail_w;
    let last_rect: Option<Rect> = ui.ctx().data(|d| d.get_temp(row_id));
    let row_hovered = last_rect
        .map(|r| ui.rect_contains_pointer(r.expand2(vec2(0.0, 2.0))))
        .unwrap_or(false);

    let is_highlighted = view_state
        .highlight_message
        .as_ref()
        .is_some_and(|(id, since)| id == &msg.id && since.elapsed() < HIGHLIGHT_DURATION);
    let show_reaction_bar =
        view_state.reaction_picker_msg_id.as_deref() == Some(msg.id.as_str());
    let show_unsend_confirm =
        view_state.confirm_unsend_msg_id.as_deref() == Some(msg.id.as_str());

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
        MessageContent::File {
            message_id,
            file_name,
            local_path,
            ..
        } => {
            let media_id = if message_id.is_empty() {
                msg.id.as_str()
            } else {
                message_id.as_str()
            };
            crate::media::resolve_display_file_name(media_id, file_name, local_path.as_deref())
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

    let mut captured_body_rect = Rect::NOTHING;
    let mut captured_meta_rect: Option<Rect> = None;

    let row_resp = ui.allocate_ui_with_layout(
        vec2(row_avail_w, 0.0),
        Layout::top_down(Align::Min),
        |ui| {
            ui.set_max_width(row_avail_w);
            if msg.is_outgoing {
                ui.with_layout(Layout::top_down(Align::Max), |ui| {
                    ui.set_max_width(row_avail_w);
                    ui.allocate_ui_with_layout(
                        vec2(row_avail_w, 0.0),
                        Layout::right_to_left(Align::Min),
                        |ui| {
                            let body_rect = render_message_body(
                                ui,
                                msg,
                                all_messages,
                                my_mid,
                                editor_id,
                                view_state,
                                copyable_text.as_deref(),
                                bubble_radius,
                                bubble_padding,
                                max_bubble_w,
                                sticker_paths,
                                download_states,
                                palette,
                                emoji_cache,
                                preview_image,
                                on_cmd,
                                on_toast,
                            );
                            captured_body_rect = body_rect;
                            if is_search_match || is_highlighted {
                                let ring_width = if is_focused_match || is_highlighted {
                                    2.5_f32
                                } else {
                                    1.5_f32
                                };
                                ui.painter().rect_stroke(
                                    body_rect.expand(2.0),
                                    bubble_radius,
                                    Stroke::new(ring_width, palette.accent),
                                    StrokeKind::Outside,
                                );
                            }
                            if show_meta {
                                captured_meta_rect = Some(render_message_meta(
                                    ui,
                                    msg,
                                    chat_type,
                                    all_messages,
                                    read_receipts,
                                    my_mid,
                                    palette,
                                    Align::Max,
                                    body_rect.height(),
                                ));
                            }
                        },
                    );

                    if show_unsend_confirm {
                        ui.add_space(4.0);
                        render_unsend_confirm_bar(
                            ui,
                            msg,
                            max_bubble_w,
                            view_state,
                            palette,
                            on_cmd,
                        );
                    }
                    if !msg.reactions.is_empty() {
                        ui.add_space(3.0);
                        render_reaction_pills(ui, msg, my_mid, emoji_cache, palette, on_cmd);
                    }
                });
            } else {
                ui.vertical(|ui| {
                    ui.set_max_width(row_avail_w);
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

                    ui.allocate_ui_with_layout(
                        vec2(row_avail_w, 0.0),
                        Layout::left_to_right(Align::Min),
                        |ui| {
                            let body_rect = render_message_body(
                                ui,
                                msg,
                                all_messages,
                                my_mid,
                                editor_id,
                                view_state,
                                copyable_text.as_deref(),
                                bubble_radius,
                                bubble_padding,
                                max_bubble_w,
                                sticker_paths,
                                download_states,
                                palette,
                                emoji_cache,
                                preview_image,
                                on_cmd,
                                on_toast,
                            );
                            captured_body_rect = body_rect;
                            if is_search_match || is_highlighted {
                                let ring_width = if is_focused_match || is_highlighted {
                                    2.5_f32
                                } else {
                                    1.5_f32
                                };
                                ui.painter().rect_stroke(
                                    body_rect.expand(2.0),
                                    bubble_radius,
                                    Stroke::new(ring_width, palette.accent),
                                    StrokeKind::Outside,
                                );
                            }
                            if show_meta {
                                captured_meta_rect = Some(render_message_meta(
                                    ui,
                                    msg,
                                    chat_type,
                                    all_messages,
                                    read_receipts,
                                    my_mid,
                                    palette,
                                    Align::Min,
                                    body_rect.height(),
                                ));
                            }
                        },
                    );

                    if !msg.reactions.is_empty() {
                        ui.add_space(3.0);
                        render_reaction_pills(ui, msg, my_mid, emoji_cache, palette, on_cmd);
                    }
                });
            }
        },
    );

    let r = row_resp.response.rect;
    let full_row_rect = Rect::from_min_max(pos2(row_min_x, r.min.y), pos2(row_max_x, r.max.y));
    ui.ctx()
        .data_mut(|d| d.insert_temp(row_id, full_row_rect));

    let actions_rect = compute_hover_actions_rect(
        captured_body_rect,
        captured_meta_rect,
        row_min_x,
        row_max_x,
        msg.is_outgoing,
        copyable_text.is_some(),
    );
    let mut toggled_reaction_picker = false;
    if (row_hovered || show_reaction_bar) && captured_body_rect.is_positive() {
        let mut overlay_ui = ui.new_child(
            UiBuilder::new()
                .id_salt(("hover_actions_overlay", &msg.id))
                .max_rect(actions_rect)
                .layout(Layout::left_to_right(Align::Center)),
        );
        toggled_reaction_picker = render_hover_actions(
            &mut overlay_ui,
            msg,
            copyable_text.as_deref(),
            editor_id,
            view_state,
            palette,
            on_toast,
        );
    }

    let show_reaction_bar_now =
        view_state.reaction_picker_msg_id.as_deref() == Some(msg.id.as_str());
    if show_reaction_bar_now && captured_body_rect.is_positive() {
        let clip_rect = ui.clip_rect();
        if captured_body_rect.intersects(clip_rect) {
            let bar_pos = compute_reaction_bar_pos(
                captured_body_rect,
                clip_rect,
                msg.is_outgoing,
                REACTION_BAR_SIZE,
            );
            let area_resp = Area::new(Id::new(("floating_reaction_bar", &msg.id)))
                .order(Order::Middle)
                .movable(false)
                .fixed_pos(bar_pos)
                .show(ui.ctx(), |ui| {
                    render_floating_reaction_bar(
                        ui,
                        msg,
                        my_mid,
                        view_state,
                        emoji_cache,
                        palette,
                        on_cmd,
                    );
                });

            let should_dismiss = ui.ctx().input(|i| {
                if i.key_pressed(Key::Escape) {
                    return true;
                }
                if !toggled_reaction_picker && i.pointer.any_pressed() {
                    let inside = i.pointer.interact_pos().is_some_and(|p| {
                        area_resp.response.rect.contains(p) || actions_rect.contains(p)
                    });
                    return !inside;
                }
                false
            });
            if should_dismiss {
                view_state.reaction_picker_msg_id = None;
            }
        }
    }

    full_row_rect
}

fn render_hover_actions(
    ui: &mut Ui,
    msg: &ChatMessage,
    copyable_text: Option<&str>,
    editor_id: Id,
    view_state: &mut ChatViewState,
    palette: &LinePalette,
    on_toast: &mut dyn FnMut(String, ToastKind),
) -> bool {
    let mut toggled_reaction_picker = false;
    Frame::new()
        .fill(palette.card_bg)
        .stroke(Stroke::new(1.0_f32, palette.border))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::symmetric(HOVER_PILL_PAD_X, HOVER_PILL_PAD_Y))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = HOVER_BTN_SPACING;
                if icons::icon_button(
                    ui,
                    IconKind::Reply,
                    HOVER_BTN_SIZE,
                    13.5,
                    "ตอบกลับ",
                    view_state.reply_target_id.as_deref() == Some(msg.id.as_str()),
                    palette,
                )
                .clicked()
                {
                    view_state.reply_target_id = Some(msg.id.clone());
                    view_state.reaction_picker_msg_id = None;
                    view_state.confirm_unsend_msg_id = None;
                    ui.memory_mut(|m| m.request_focus(editor_id));
                }

                let picker_active =
                    view_state.reaction_picker_msg_id.as_deref() == Some(msg.id.as_str());
                if icons::icon_button(
                    ui,
                    IconKind::Smile,
                    HOVER_BTN_SIZE,
                    13.5,
                    "รีแอคชัน",
                    picker_active,
                    palette,
                )
                .clicked()
                {
                    toggled_reaction_picker = true;
                    if picker_active {
                        view_state.reaction_picker_msg_id = None;
                    } else {
                        view_state.reaction_picker_msg_id = Some(msg.id.clone());
                        view_state.confirm_unsend_msg_id = None;
                    }
                }

                if let Some(txt) = copyable_text {
                    render_copy_button(ui, txt, palette, on_toast);
                }
            });
        });
    toggled_reaction_picker
}

fn render_floating_reaction_bar(
    ui: &mut Ui,
    msg: &ChatMessage,
    my_mid: Option<&str>,
    view_state: &mut ChatViewState,
    emoji_cache: &mut ColorEmojiCache,
    palette: &LinePalette,
    on_cmd: &mut dyn FnMut(UiCommand),
) {
    let my_kind = current_my_reaction(msg, my_mid);
    let ctx = ui.ctx().clone();
    Frame::new()
        .fill(palette.card_bg)
        .stroke(Stroke::new(1.0_f32, palette.border))
        .corner_radius(CornerRadius::same(16))
        .inner_margin(Margin::symmetric(6, 4))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                for kind in ReactionKind::ALL {
                    let is_mine = my_kind == Some(kind);
                    let (rect, resp) = ui.allocate_exact_size(vec2(28.0, 28.0), Sense::click());
                    let resp = resp
                        .on_hover_cursor(CursorIcon::PointingHand)
                        .on_hover_text(kind.label());
                    if is_mine {
                        ui.painter().rect_filled(
                            rect,
                            CornerRadius::same(14),
                            palette.selected_chat_bg,
                        );
                    } else if resp.hovered() {
                        ui.painter()
                            .rect_filled(rect, CornerRadius::same(14), palette.hover_chat_bg);
                    }

                    if let Some(tex) = emoji_cache.get_or_load_texture(&ctx, kind.emoji()) {
                        let icon_rect =
                            Rect::from_center_size(rect.center(), vec2(20.0, 20.0));
                        Image::new((tex.id(), vec2(20.0, 20.0)))
                            .fit_to_exact_size(vec2(20.0, 20.0))
                            .paint_at(ui, icon_rect);
                    } else {
                        ui.painter().text(
                            rect.center(),
                            Align2::CENTER_CENTER,
                            kind.emoji(),
                            FontId::proportional(16.0),
                            palette.primary_text,
                        );
                    }

                    if resp.clicked() {
                        let next_reaction = if is_mine { None } else { Some(kind) };
                        on_cmd(UiCommand::ReactMessage {
                            chat_mid: msg.chat_mid.clone(),
                            message_id: msg.id.clone(),
                            reaction: next_reaction,
                        });
                        view_state.reaction_picker_msg_id = None;
                    }
                }
            });
        });
}

fn render_unsend_confirm_bar(
    ui: &mut Ui,
    msg: &ChatMessage,
    max_w: f32,
    view_state: &mut ChatViewState,
    palette: &LinePalette,
    on_cmd: &mut dyn FnMut(UiCommand),
) {
    Frame::new()
        .fill(palette.card_bg)
        .stroke(Stroke::new(1.0_f32, palette.error_text))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::symmetric(10, 6))
        .show(ui, |ui| {
            ui.set_max_width((max_w - 22.0).max(74.0));
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                ui.label(
                    RichText::new("ยืนยันยกเลิกข้อความ?")
                        .small()
                        .strong()
                        .color(palette.primary_text),
                );
                if ui
                    .add(
                        Button::new(RichText::new("ยกเลิก").small().color(palette.primary_text))
                            .fill(palette.surface_subtle)
                            .stroke(Stroke::new(1.0_f32, palette.border))
                            .corner_radius(CornerRadius::same(6)),
                    )
                    .clicked()
                {
                    view_state.confirm_unsend_msg_id = None;
                }
                if ui
                    .add(
                        Button::new(RichText::new("ยืนยัน").small().strong().color(Color32::WHITE))
                            .fill(palette.error_text)
                            .stroke(Stroke::NONE)
                            .corner_radius(CornerRadius::same(6)),
                    )
                    .clicked()
                {
                    on_cmd(UiCommand::UnsendMessage {
                        chat_mid: msg.chat_mid.clone(),
                        message_id: msg.id.clone(),
                    });
                    view_state.confirm_unsend_msg_id = None;
                }
            });
        });
}

fn render_reaction_pills(
    ui: &mut Ui,
    msg: &ChatMessage,
    my_mid: Option<&str>,
    emoji_cache: &mut ColorEmojiCache,
    palette: &LinePalette,
    on_cmd: &mut dyn FnMut(UiCommand),
) {
    let aggregated = aggregate_reactions(&msg.reactions, my_mid);
    if aggregated.is_empty() {
        return;
    }
    let ctx = ui.ctx().clone();
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = vec2(4.0, 4.0);
        for (kind, count, reacted_by_me) in aggregated {
            let fill = if reacted_by_me {
                palette.selected_chat_bg
            } else {
                palette.card_bg
            };
            let stroke = if reacted_by_me {
                Stroke::new(1.0_f32, palette.accent)
            } else {
                Stroke::new(1.0_f32, palette.border)
            };
            let pill_resp = ui
                .scope_builder(
                    UiBuilder::new()
                        .id_salt(("reaction_pill", &msg.id, kind.as_str()))
                        .sense(Sense::click()),
                    |ui| {
                        Frame::new()
                            .fill(fill)
                            .stroke(stroke)
                            .corner_radius(CornerRadius::same(11))
                            .inner_margin(Margin::symmetric(6, 2))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 3.0;
                                    if let Some(tex) =
                                        emoji_cache.get_or_load_texture(&ctx, kind.emoji())
                                    {
                                        ui.add(
                                            Image::new((tex.id(), vec2(14.0, 14.0)))
                                                .fit_to_exact_size(vec2(14.0, 14.0)),
                                        );
                                    } else {
                                        ui.label(RichText::new(kind.emoji()).size(12.5));
                                    }
                                    ui.label(
                                        RichText::new(count.to_string())
                                            .size(11.0)
                                            .strong()
                                            .color(if reacted_by_me {
                                                palette.accent
                                            } else {
                                                palette.muted_text
                                            }),
                                    );
                                });
                            });
                    },
                )
                .response
                .on_hover_cursor(CursorIcon::PointingHand)
                .on_hover_text(kind.label());

            if pill_resp.clicked() {
                on_cmd(UiCommand::ReactMessage {
                    chat_mid: msg.chat_mid.clone(),
                    message_id: msg.id.clone(),
                    reaction: if reacted_by_me { None } else { Some(kind) },
                });
            }
        }
    });
}

/// Resolve the sender label and preview text shown in a reply quote chip.
fn resolve_reply_quote_text(all_messages: &[ChatMessage], ref_id: &str) -> (String, String) {
    let target = all_messages.iter().find(|m| m.id == ref_id);
    let sender = match target {
        Some(m) if m.is_outgoing => "คุณ".to_string(),
        Some(m) => m
            .sender_name
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(&m.sender_mid)
            .to_string(),
        None => "ข้อความต้นทาง".to_string(),
    };
    let preview = match target {
        Some(m) if m.is_unsent => "ยกเลิกข้อความแล้ว".to_string(),
        Some(m) => m
            .content
            .preview_text()
            .replace(['\r', '\n'], " ")
            .trim()
            .to_string(),
        None => "ข้อความต้นทาง".to_string(),
    };
    (sender, preview)
}

/// Estimate the outer width of the reply quote chip before laying it out.
fn estimate_reply_chip_width(ui: &Ui, sender: &str, preview: &str, max_w: f32) -> f32 {
    let sender_w = ui.fonts(|fonts| {
        fonts
            .layout_no_wrap(
                sender.to_owned(),
                FontId::proportional(11.0),
                Color32::WHITE,
            )
            .size()
            .x
    });
    let preview_w = ui.fonts(|fonts| {
        fonts
            .layout_no_wrap(
                preview.to_owned(),
                FontId::proportional(11.5),
                Color32::WHITE,
            )
            .size()
            .x
    });
    let label_max = (max_w - 24.0).max(120.0);
    let text_w = sender_w.max(preview_w).min((label_max - 9.0).max(0.0));
    // Bar (3) + spacing (6) + text + frame inner margins (8 * 2).
    (text_w + 25.0).min(label_max + 16.0)
}

fn estimate_plain_text_width(ui: &Ui, text: &str, color: Color32, max_w: f32) -> f32 {
    let font_id = egui::TextStyle::Body.resolve(ui.style());
    let job =
        egui::text::LayoutJob::simple(text.to_owned(), font_id, color, max_w.max(1.0));
    ui.fonts(|fonts| fonts.layout_job(job)).size().x
}

fn estimate_url_text_width(ui: &Ui, text: &str, max_w: f32) -> f32 {
    let font_id = egui::TextStyle::Body.resolve(ui.style());
    let avail = max_w.max(1.0);
    let mut max_row_width = 0.0_f32;
    for line in text.split('\n') {
        let mut row_width = 0.0_f32;
        let mut push_item = |width: f32| {
            let width = width.min(avail);
            if row_width > 0.0 && row_width + width > avail {
                max_row_width = max_row_width.max(row_width);
                row_width = width;
            } else {
                row_width += width;
            }
        };
        for seg in split_text_and_urls(line) {
            let segment = match seg {
                TextSegment::Plain(p) => p,
                TextSegment::Url(u) => u,
            };
            let segment_width = ui.fonts(|fonts| {
                fonts
                    .layout_no_wrap(segment.to_owned(), font_id.clone(), Color32::WHITE)
                    .size()
                    .x
            });
            push_item(segment_width);
        }
        max_row_width = max_row_width.max(row_width);
    }
    max_row_width
}

/// Estimate the natural content width of a text message bubble so outgoing bubbles
/// can be anchored to the right edge while keeping their content left-aligned.
fn estimate_text_bubble_content_width(
    ui: &Ui,
    text: &str,
    text_color: Color32,
    max_content_w: f32,
    has_urls: bool,
    emoji_cache: &mut ColorEmojiCache,
) -> f32 {
    let emoji_size = ui.text_style_height(&egui::TextStyle::Body) * 1.15;
    let width = if has_urls {
        estimate_url_text_width(ui, text, max_content_w)
    } else if let Some(width) =
        emoji::measure_color_emoji_text_width(ui, text, emoji_size, max_content_w, emoji_cache)
    {
        width.min(max_content_w)
    } else {
        estimate_plain_text_width(ui, text, text_color, max_content_w)
    };
    width.min(max_content_w)
}

fn render_reply_quote_chip(
    ui: &mut Ui,
    ref_id: &str,
    all_messages: &[ChatMessage],
    is_outgoing_bubble: bool,
    max_w: f32,
    view_state: &mut ChatViewState,
    palette: &LinePalette,
) {
    let target = all_messages.iter().find(|m| m.id == ref_id);
    let sender = match target {
        Some(m) if m.is_outgoing => "คุณ".to_string(),
        Some(m) => m
            .sender_name
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(&m.sender_mid)
            .to_string(),
        None => "ข้อความต้นทาง".to_string(),
    };
    let preview = match target {
        Some(m) if m.is_unsent => "ยกเลิกข้อความแล้ว".to_string(),
        Some(m) => m
            .content
            .preview_text()
            .replace(['\r', '\n'], " ")
            .trim()
            .to_string(),
        None => "ข้อความต้นทาง".to_string(),
    };

    let (chip_fill, bar_color, sender_color, preview_color) = if is_outgoing_bubble {
        (
            Color32::from_rgba_unmultiplied(0, 0, 0, 32),
            Color32::from_rgba_unmultiplied(255, 255, 255, 220),
            palette.outgoing_text,
            palette.outgoing_text.linear_multiply(0.88),
        )
    } else {
        (
            palette.surface_subtle,
            palette.accent,
            palette.accent,
            palette.muted_text,
        )
    };

    let chip_resp = ui
        .scope_builder(
            UiBuilder::new()
                .id_salt(("reply_quote_chip", ref_id))
                .sense(Sense::click()),
            |ui| {
                Frame::new()
                    .fill(chip_fill)
                    .corner_radius(CornerRadius::same(8))
                    .inner_margin(Margin::symmetric(8, 5))
                    .show(ui, |ui| {
                        ui.set_max_width((max_w - 16.0).max(48.0));
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            let (bar_rect, _) =
                                ui.allocate_exact_size(vec2(3.0, 26.0), Sense::hover());
                            ui.painter()
                                .rect_filled(bar_rect, CornerRadius::same(2), bar_color);
                            ui.vertical(|ui| {
                                ui.spacing_mut().item_spacing.y = 1.0;
                                ui.add(
                                    Label::new(
                                        RichText::new(sender)
                                            .size(11.0)
                                            .strong()
                                            .color(sender_color),
                                    )
                                    .truncate(),
                                );
                                ui.add(
                                    Label::new(
                                        RichText::new(preview)
                                            .size(11.5)
                                            .color(preview_color),
                                    )
                                    .truncate(),
                                );
                            });
                        });
                    });
            },
        )
        .response
        .on_hover_cursor(CursorIcon::PointingHand)
        .on_hover_text("คลิกเพื่อไปยังข้อความต้นทาง");

    if chip_resp.clicked() {
        view_state.jump_to_message_id = Some(ref_id.to_string());
        view_state.highlight_message = Some((ref_id.to_string(), Instant::now()));
        ui.ctx().request_repaint();
    }
}

#[allow(clippy::too_many_arguments)]
fn render_message_context_menu(
    ui: &mut Ui,
    msg: &ChatMessage,
    copyable_text: Option<&str>,
    my_mid: Option<&str>,
    editor_id: Id,
    view_state: &mut ChatViewState,
    emoji_cache: &mut ColorEmojiCache,
    palette: &LinePalette,
    preview_image: &mut ImagePreviewState,
    on_cmd: &mut dyn FnMut(UiCommand),
    on_toast: &mut dyn FnMut(String, ToastKind),
) {
    let ctx = ui.ctx().clone();
    let my_kind = current_my_reaction(msg, my_mid);

    // Quick 6-emoji reaction row at top of context menu
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 2.0;
        for kind in ReactionKind::ALL {
            let is_mine = my_kind == Some(kind);
            let (rect, resp) = ui.allocate_exact_size(vec2(26.0, 26.0), Sense::click());
            let resp = resp
                .on_hover_cursor(CursorIcon::PointingHand)
                .on_hover_text(kind.label());
            if is_mine {
                ui.painter()
                    .rect_filled(rect, CornerRadius::same(13), palette.selected_chat_bg);
            } else if resp.hovered() {
                ui.painter()
                    .rect_filled(rect, CornerRadius::same(13), palette.hover_chat_bg);
            }
            if let Some(tex) = emoji_cache.get_or_load_texture(&ctx, kind.emoji()) {
                let icon_rect = Rect::from_center_size(rect.center(), vec2(18.0, 18.0));
                Image::new((tex.id(), vec2(18.0, 18.0)))
                    .fit_to_exact_size(vec2(18.0, 18.0))
                    .paint_at(ui, icon_rect);
            } else {
                ui.painter().text(
                    rect.center(),
                    Align2::CENTER_CENTER,
                    kind.emoji(),
                    FontId::proportional(15.0),
                    palette.primary_text,
                );
            }
            if resp.clicked() {
                on_cmd(UiCommand::ReactMessage {
                    chat_mid: msg.chat_mid.clone(),
                    message_id: msg.id.clone(),
                    reaction: if is_mine { None } else { Some(kind) },
                });
                ui.close_menu();
            }
        }
    });

    ui.separator();

    if !msg.is_unsent && ui.button("เตือนฉัน…").clicked() {
        view_state.reminder_request = Some((msg.id.clone(), msg.content.preview_text()));
        ui.close_menu();
    }
    if !msg.is_unsent && ui.button("เลือกหลายข้อความ").clicked() {
        view_state
            .selection
            .get_or_insert_with(Default::default)
            .insert(msg.id.clone());
        ui.close_menu();
    }
    if msg.can_forward() && ui.button("ส่งต่อ…").clicked() {
        view_state.forward_request = vec![msg.clone()];
        ui.close_menu();
    }

    if !msg.is_unsent && ui.button("บันทึกข้อความ").clicked() {
        on_cmd(UiCommand::SetSavedMessage {
            message_id: msg.id.clone(),
            saved: true,
        });
        ui.close_menu();
    }

    if ui.button("ตอบกลับ").clicked() {
        view_state.reply_target_id = Some(msg.id.clone());
        view_state.reaction_picker_msg_id = None;
        view_state.confirm_unsend_msg_id = None;
        ui.memory_mut(|m| m.request_focus(editor_id));
        ui.close_menu();
    }

    if let Some(txt) = copyable_text {
        if ui.button("คัดลอกข้อความ").clicked() {
            ui.ctx().copy_text(txt.to_string());
            on_toast("คัดลอกข้อความแล้ว".to_string(), ToastKind::Info);
            ui.close_menu();
        }
        if let Some(url) = first_url_in_text(txt) {
            if ui.button("คัดลอกลิงก์").clicked() {
                ui.ctx().copy_text(url.to_string());
                on_toast("คัดลอกลิงก์แล้ว".to_string(), ToastKind::Info);
                ui.close_menu();
            }
        }
    }

    if !msg.is_unsent {
        if let MessageContent::Text(txt) = &msg.content {
            let trimmed = txt.trim();
            if !trimmed.is_empty() && ui.button("ประกาศข้อความ").clicked() {
                on_cmd(UiCommand::AnnounceMessage {
                    chat_mid: msg.chat_mid.clone(),
                    message_id: msg.id.clone(),
                    text: trimmed.to_string(),
                });
                ui.close_menu();
            }
        }
    }

    if let MessageContent::Image {
        local_path: Some(path),
        ..
    } = &msg.content
    {
        if crate::media::is_non_empty_file(path) && ui.button("ดูรูปภาพ").clicked() {
            preview_image.open(path.clone());
            ui.close_menu();
        }
    }

    if let Some(att) = msg.attachment() {
        let media_path = local_media_path_of(&msg.content);
        let (clean_filename, has_copyable_name) = match &msg.content {
            MessageContent::File {
                message_id,
                file_name,
                local_path,
                ..
            } => {
                let media_id = if message_id.is_empty() {
                    msg.id.as_str()
                } else {
                    message_id.as_str()
                };
                match crate::media::resolve_display_file_name(
                    media_id,
                    file_name,
                    local_path.as_deref().or(media_path),
                ) {
                    Some(name) => (name, true),
                    None => (
                        crate::media::suggested_save_filename(
                            att.kind,
                            &att.id,
                            att.filename.as_deref(),
                            media_path,
                        ),
                        false,
                    ),
                }
            }
            _ => {
                let suggested = crate::media::suggested_save_filename(
                    att.kind,
                    &att.id,
                    att.filename.as_deref(),
                    media_path,
                );
                let has_name = att.filename.as_deref().is_some_and(|n| !n.trim().is_empty());
                (suggested, has_name)
            }
        };
        if let Some(media_path) = media_path {
            if ui.button("เปิดไฟล์").clicked() {
                open_local_file(media_path, on_toast);
                ui.close_menu();
            }
            if ui.button("บันทึกเป็น…").clicked() {
                on_cmd(UiCommand::SaveMediaAs {
                    message_id: att.id.clone(),
                    kind: att.kind,
                    suggested_filename: att.filename.clone(),
                    cached_path: Some(media_path.to_path_buf()),
                });
                ui.close_menu();
            }
            if ui.button("คัดลอกชื่อไฟล์").clicked() {
                ui.ctx().copy_text(clean_filename);
                on_toast("คัดลอกชื่อไฟล์แล้ว".to_string(), ToastKind::Info);
                ui.close_menu();
            }
        } else {
            if att.kind != MediaKind::Image && ui.button("ดาวน์โหลดและเปิด").clicked() {
                on_cmd(UiCommand::DownloadMedia {
                    message_id: att.id.clone(),
                    kind: att.kind,
                    suggested_filename: att.filename.clone(),
                    open_after: true,
                });
                ui.close_menu();
            }
            if ui.button("บันทึกเป็น…").clicked() {
                on_cmd(UiCommand::SaveMediaAs {
                    message_id: att.id.clone(),
                    kind: att.kind,
                    suggested_filename: att.filename.clone(),
                    cached_path: None,
                });
                ui.close_menu();
            }
            if has_copyable_name && ui.button("คัดลอกชื่อไฟล์").clicked() {
                ui.ctx().copy_text(clean_filename);
                on_toast("คัดลอกชื่อไฟล์แล้ว".to_string(), ToastKind::Info);
                ui.close_menu();
            }
        }
    }

    if !msg.is_outgoing {
        if let Some(sender_name) = msg.sender_name.as_deref().filter(|s| !s.is_empty()) {
            if ui.button("คัดลอกชื่อผู้ส่ง").clicked() {
                ui.ctx().copy_text(sender_name.to_string());
                on_toast("คัดลอกชื่อผู้ส่งแล้ว".to_string(), ToastKind::Info);
                ui.close_menu();
            }
        }
    }

    if msg.is_outgoing && !msg.is_unsent {
        ui.separator();
        if ui
            .button(RichText::new("ยกเลิกข้อความ").color(palette.error_text))
            .clicked()
        {
            view_state.confirm_unsend_msg_id = Some(msg.id.clone());
            view_state.reaction_picker_msg_id = None;
            ui.close_menu();
        }
    }
}

pub(super) fn render_copy_button(
    ui: &mut Ui,
    text: &str,
    palette: &LinePalette,
    on_toast: &mut dyn FnMut(String, ToastKind),
) {
    let resp = icons::icon_button(
        ui,
        IconKind::Copy,
        HOVER_BTN_SIZE,
        13.5,
        "คัดลอกข้อความ",
        false,
        palette,
    );
    if resp.clicked() {
        ui.ctx().copy_text(text.to_string());
        on_toast("คัดลอกข้อความแล้ว".to_string(), ToastKind::Info);
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn render_message_meta(
    ui: &mut Ui,
    msg: &ChatMessage,
    chat_type: ChatType,
    all_messages: &[ChatMessage],
    read_receipts: &[ReadReceipt],
    my_mid: Option<&str>,
    palette: &LinePalette,
    align: Align,
    row_height: f32,
) -> Rect {
    let time_str = format_time_hm(msg.created_at);
    let read_label = if msg.is_outgoing {
        let count = count_message_readers(msg, all_messages, read_receipts, my_mid);
        format_read_receipt_label(chat_type, count)
    } else {
        None
    };

    let meta_w = ui.available_width().max(48.0);
    let target_h = row_height.max(18.0);
    let mut tight_rect = Rect::NOTHING;

    ui.allocate_ui_with_layout(
        vec2(meta_w, target_h),
        Layout::bottom_up(align),
        |ui| {
            ui.spacing_mut().item_spacing.y = 1.0;
            let time_row_layout = if align == Align::Max {
                Layout::right_to_left(Align::Center)
            } else {
                Layout::left_to_right(Align::Center)
            };
            ui.allocate_ui_with_layout(vec2(meta_w, 16.0), time_row_layout, |ui| {
                ui.spacing_mut().item_spacing.x = 3.0;
                if align == Align::Max {
                    let time_resp = ui.label(
                        RichText::new(time_str)
                            .size(11.5)
                            .color(palette.muted_text),
                    );
                    tight_rect = time_resp.rect;
                    if msg.is_outgoing {
                        let (check_rect, _) =
                            ui.allocate_exact_size(vec2(11.0, 11.0), Sense::hover());
                        icons::paint_icon(
                            ui.painter(),
                            check_rect,
                            IconKind::Check,
                            palette.accent,
                            1.5,
                        );
                        tight_rect = tight_rect.union(check_rect);
                    }
                } else {
                    if msg.is_outgoing {
                        let (check_rect, _) =
                            ui.allocate_exact_size(vec2(11.0, 11.0), Sense::hover());
                        icons::paint_icon(
                            ui.painter(),
                            check_rect,
                            IconKind::Check,
                            palette.accent,
                            1.5,
                        );
                        tight_rect = check_rect;
                    }
                    let time_resp = ui.label(
                        RichText::new(time_str)
                            .size(11.5)
                            .color(palette.muted_text),
                    );
                    tight_rect = if tight_rect.is_positive() {
                        tight_rect.union(time_resp.rect)
                    } else {
                        time_resp.rect
                    };
                }
            });
            if let Some(label) = read_label {
                let read_resp = ui.label(RichText::new(label).size(10.5).color(palette.accent));
                tight_rect = if tight_rect.is_positive() {
                    tight_rect.union(read_resp.rect)
                } else {
                    read_resp.rect
                };
            }
        },
    );

    tight_rect
}

pub(super) fn compute_chat_image_max_size(max_bubble_w: f32) -> Vec2 {
    vec2(max_bubble_w.clamp(96.0, 260.0), 260.0)
}

pub(super) fn clamp_size_preserving_aspect(size: Vec2, max_size: Vec2) -> Vec2 {
    if size.x <= 0.0 || size.y <= 0.0 {
        return vec2(max_size.x.min(180.0), max_size.y.min(120.0));
    }
    let scale = (max_size.x / size.x).min(max_size.y / size.y).min(1.0);
    size * scale
}

// In right-to-left rows the cursor extends to negative infinity on the left.
// Anchor the preload check to the same finite edge as the actual widget.
fn media_candidate_rect(ui: &Ui, size: Vec2) -> Rect {
    let available = ui.available_rect_before_wrap();
    let anchor = if ui.layout().prefer_right_to_left() {
        Align2::RIGHT_TOP
    } else {
        Align2::LEFT_TOP
    };
    anchor.align_size_within_rect(size, available)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn render_message_body(
    ui: &mut Ui,
    msg: &ChatMessage,
    all_messages: &[ChatMessage],
    my_mid: Option<&str>,
    editor_id: Id,
    view_state: &mut ChatViewState,
    copyable_text: Option<&str>,
    bubble_radius: CornerRadius,
    bubble_padding: Margin,
    max_bubble_w: f32,
    sticker_paths: &HashMap<String, PathBuf>,
    download_states: &HashMap<String, DownloadState>,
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

    let body_scope = ui.scope_builder(
        UiBuilder::new()
            .id_salt(("msg_body_ctx", &msg.id))
            .sense(Sense::click()),
        |ui| {
            // For non-Text messages with a reply target, stack quote chip above the media/card
            // so right-to-left rows do not place them side-by-side and inflate row width.
            let reply_ref_for_media = if !matches!(msg.content, MessageContent::Text(_)) {
                msg.reply_to_message_id.as_deref()
            } else {
                None
            };
            let mut render_inner = |ui: &mut Ui| {
                if let Some(ref_id) = reply_ref_for_media {
                    render_reply_quote_chip(
                        ui,
                        ref_id,
                        all_messages,
                        false,
                        max_bubble_w,
                        view_state,
                        palette,
                    );
                    ui.add_space(4.0);
                }

                match &msg.content {
                MessageContent::Text(txt) => {
                    let pad_x = f32::from(bubble_padding.left + bubble_padding.right);
                    let text_inner_w = (max_bubble_w - pad_x).max(60.0);
                    let has_urls = first_url_in_text(txt).is_some();
                    let outgoing_outer_w = if msg.is_outgoing {
                        let content_w = estimate_text_bubble_content_width(
                            ui,
                            txt,
                            text_color,
                            text_inner_w,
                            has_urls,
                            emoji_cache,
                        );
                        let quote_w = msg.reply_to_message_id.as_deref().map_or(0.0, |ref_id| {
                            let (sender, preview) = resolve_reply_quote_text(all_messages, ref_id);
                            estimate_reply_chip_width(ui, &sender, &preview, text_inner_w)
                        });
                        let inner_w = content_w.max(quote_w).min(text_inner_w);
                        Some((inner_w + pad_x + 1.0).min(max_bubble_w))
                    } else {
                        None
                    };
                    let mut render_text_bubble = |ui: &mut Ui| {
                    Frame::new()
                        .fill(bubble_bg)
                        .corner_radius(bubble_radius)
                        .inner_margin(bubble_padding)
                        .show(ui, |ui| {
                            ui.set_max_width(text_inner_w);
                            if msg.is_outgoing {
                                ui.visuals_mut().selection.bg_fill =
                                    Color32::from_rgba_unmultiplied(255, 255, 255, 96);
                                ui.visuals_mut().selection.stroke =
                                    Stroke::new(1.0_f32, Color32::WHITE);
                            } else {
                                ui.visuals_mut().selection.bg_fill =
                                    Color32::from_rgba_unmultiplied(
                                        palette.accent.r(),
                                        palette.accent.g(),
                                        palette.accent.b(),
                                        72,
                                    );
                                ui.visuals_mut().selection.stroke =
                                    Stroke::new(1.0_f32, palette.primary_text);
                            }

                            if let Some(ref_id) = msg.reply_to_message_id.as_deref() {
                                render_reply_quote_chip(
                                    ui,
                                    ref_id,
                                    all_messages,
                                    msg.is_outgoing,
                                    text_inner_w,
                                    view_state,
                                    palette,
                                );
                                ui.add_space(5.0);
                            }

                            let label_resp = if has_urls {
                                let link_color = if msg.is_outgoing {
                                    palette.outgoing_text
                                } else {
                                    palette.accent
                                };
                                let mut combined: Option<egui::Response> = None;
                                let mut union_resp = |resp: egui::Response| {
                                    combined = Some(match combined.take() {
                                        Some(prev) => prev.union(resp),
                                        None => resp,
                                    });
                                };
                                ui.vertical(|ui| {
                                    ui.spacing_mut().item_spacing.y = 2.0;
                                    for line in txt.split('\n') {
                                        if line.is_empty() {
                                            ui.add_space(6.0);
                                            continue;
                                        }
                                        ui.horizontal_wrapped(|ui| {
                                            ui.spacing_mut().item_spacing.x = 0.0;
                                            let emoji_size =
                                                ui.text_style_height(&egui::TextStyle::Body) * 1.15;
                                            for seg in split_text_and_urls(line) {
                                                match seg {
                                                    TextSegment::Plain(p) => {
                                                        let r = emoji::render_rich_emoji_text(
                                                            ui,
                                                            p,
                                                            text_color,
                                                            emoji_size,
                                                            emoji_cache,
                                                        );
                                                        union_resp(r);
                                                    }
                                                    TextSegment::Url(url) => {
                                                        let r = ui
                                                            .add(
                                                                Label::new(
                                                                    RichText::new(url)
                                                                        .color(link_color)
                                                                        .underline(),
                                                                )
                                                                .wrap()
                                                                .sense(Sense::click()),
                                                            )
                                                            .on_hover_cursor(
                                                                CursorIcon::PointingHand,
                                                            )
                                                            .on_hover_text(url);
                                                        if r.clicked() {
                                                            if let Err(err) =
                                                                flex_view::open_external_url(url)
                                                            {
                                                                warn!(
                                                                    "Failed to open inline URL {url}: {err}"
                                                                );
                                                                on_toast(
                                                                    format!(
                                                                        "เปิดลิงก์ไม่สำเร็จ: {err}"
                                                                    ),
                                                                    ToastKind::Error,
                                                                );
                                                            }
                                                        }
                                                        union_resp(r);
                                                    }
                                                }
                                            }
                                        });
                                    }
                                });
                                combined.unwrap_or_else(|| ui.allocate_response(vec2(0.0, 0.0), Sense::hover()))
                            } else {
                                let emoji_size =
                                    ui.text_style_height(&egui::TextStyle::Body) * 1.15;
                                emoji::render_rich_emoji_text(
                                    ui,
                                    txt,
                                    text_color,
                                    emoji_size,
                                    emoji_cache,
                                )
                            };
                            label_resp.context_menu(|ui| {
                                render_message_context_menu(
                                    ui,
                                    msg,
                                    copyable_text,
                                    my_mid,
                                    editor_id,
                                    view_state,
                                    emoji_cache,
                                    palette,
                                    preview_image,
                                    on_cmd,
                                    on_toast,
                                );
                            });
                        })
                    };
                    if let Some(outer_w) = outgoing_outer_w {
                        ui.allocate_ui_with_layout(
                            vec2(outer_w, 0.0),
                            Layout::top_down(Align::Min),
                            |ui| {
                                render_text_bubble(ui);
                            },
                        );
                    } else {
                        render_text_bubble(ui);
                    }
                }

                MessageContent::Image {
                    message_id,
                    local_path,
                } => {
                    let media_id = if message_id.is_empty() {
                        msg.id.clone()
                    } else {
                        message_id.clone()
                    };
                    let img_max = compute_chat_image_max_size(max_bubble_w);
                    let size_id = Id::new(("lazy_img_size", &msg.id));
                    let raw_remembered = ui
                        .ctx()
                        .data(|d| d.get_temp::<egui::Vec2>(size_id))
                        .unwrap_or(vec2(220.0, 160.0));
                    let remembered_size = clamp_size_preserving_aspect(raw_remembered, img_max);
                    let candidate_rect = media_candidate_rect(ui, remembered_size);

                    if !is_rect_near_viewport(
                        candidate_rect,
                        ui.clip_rect(),
                        LAZY_IMAGE_PRELOAD_MARGIN_PX,
                    ) {
                        let (rect, _) = ui.allocate_exact_size(remembered_size, Sense::hover());
                        ui.painter().rect_filled(
                            rect,
                            CornerRadius::same(12),
                            palette.surface_subtle,
                        );
                    } else if let Some(path) =
                        local_path.as_deref().filter(|p| crate::media::is_non_empty_file(p))
                    {
                        let uri = file_uri(path);
                        if let Ok(egui::load::TexturePoll::Ready { texture }) =
                            Image::new(&uri).load_for_size(ui.ctx(), img_max)
                        {
                            if texture.size.x > 1.0 && texture.size.y > 1.0 {
                                ui.ctx().data_mut(|d| d.insert_temp(size_id, texture.size));
                            }
                        }
                        let resp = ui
                            .add(
                                Image::new(uri)
                                    .fit_to_original_size(1.0)
                                    .max_width(img_max.x)
                                    .max_height(img_max.y)
                                    .corner_radius(CornerRadius::same(12))
                                    .sense(Sense::click()),
                            )
                            .on_hover_cursor(CursorIcon::PointingHand);
                        let rendered_size = resp.rect.size();
                        if rendered_size.x > 24.0 && rendered_size.y > 24.0 {
                            ui.ctx().data_mut(|d| {
                                if d.get_temp::<egui::Vec2>(size_id).is_none() {
                                    d.insert_temp(size_id, rendered_size);
                                }
                            });
                        }
                        if resp.clicked() {
                            preview_image.open(path.to_path_buf());
                        }
                        resp.context_menu(|ui| {
                            render_message_context_menu(
                                ui,
                                msg,
                                copyable_text,
                                my_mid,
                                editor_id,
                                view_state,
                                emoji_cache,
                                palette,
                                preview_image,
                                on_cmd,
                                on_toast,
                            );
                        });
                    } else {
                        if !media_id.is_empty()
                            && view_state
                                .requested_media_keys
                                .insert(format!("img:{media_id}"))
                        {
                            on_cmd(UiCommand::PrefetchMedia {
                                message_id: media_id,
                                kind: MediaKind::Image,
                            });
                        }
                        let inner_w = (img_max.x - 28.0).max(60.0);
                        Frame::new()
                            .fill(bubble_bg)
                            .corner_radius(bubble_radius)
                            .inner_margin(Margin::symmetric(14, 12))
                            .show(ui, |ui| {
                                ui.set_min_size(vec2(inner_w.min(160.0), 86.0));
                                ui.set_max_width(inner_w);
                                ui.set_max_height(110.0);
                                ui.centered_and_justified(|ui| {
                                    ui.horizontal_wrapped(|ui| {
                                        ui.spinner();
                                        ui.label(
                                            RichText::new("กำลังโหลดรูปภาพ...")
                                                .small()
                                                .color(text_color),
                                        );
                                    });
                                });
                            });
                    }
                }

        MessageContent::Sticker {
            sticker_id,
            local_path,
            ..
        } => {
            let sticker_size = vec2(128.0, 128.0);
            let candidate_rect = media_candidate_rect(ui, sticker_size);
            if !is_rect_near_viewport(
                candidate_rect,
                ui.clip_rect(),
                LAZY_IMAGE_PRELOAD_MARGIN_PX,
            ) {
                let (rect, _) = ui.allocate_exact_size(sticker_size, Sense::hover());
                ui.painter()
                    .rect_filled(rect, CornerRadius::same(12), palette.surface_subtle);
            } else {
                let resolved = local_path
                    .as_ref()
                    .or_else(|| sticker_paths.get(sticker_id))
                    .filter(|p| crate::media::is_non_empty_file(p));

                if let Some(path) = resolved {
                    ui.add(
                        Image::new(file_uri(path))
                            .fit_to_original_size(1.0)
                            .max_width(128.0)
                            .max_height(128.0),
                    );
                } else {
                    if !sticker_id.is_empty()
                        && view_state
                            .requested_media_keys
                            .insert(format!("sticker:{sticker_id}"))
                    {
                        on_cmd(UiCommand::PrefetchSticker {
                            sticker_id: sticker_id.clone(),
                        });
                    }
                    Frame::new()
                        .fill(palette.card_bg)
                        .corner_radius(CornerRadius::same(10))
                        .stroke(Stroke::new(1.0_f32, palette.border))
                        .inner_margin(Margin::symmetric(12, 10))
                        .show(ui, |ui| {
                            ui.set_max_width((max_bubble_w - 26.0).max(60.0));
                            ui.horizontal_wrapped(|ui| {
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
            let card_max_w = max_bubble_w.clamp(96.0, 280.0);
            let card_inner_w = (card_max_w - 22.0).max(74.0);
            let preview_max = vec2(card_inner_w.min(240.0), 150.0);
            let vprev_size_id = Id::new(("lazy_vprev_size", &msg.id));
            let raw_vprev_size = ui
                .ctx()
                .data(|d| d.get_temp::<egui::Vec2>(vprev_size_id))
                .unwrap_or(vec2(240.0, 140.0));
            let remembered_vprev_size =
                clamp_size_preserving_aspect(raw_vprev_size, preview_max);
            Frame::new()
                .fill(palette.card_bg)
                .stroke(Stroke::new(1.0_f32, palette.border))
                .corner_radius(CornerRadius::same(12))
                .inner_margin(Margin::same(10))
                .show(ui, |ui| {
                    ui.set_max_width(card_inner_w);
                    ui.vertical(|ui| {
                        let candidate_rect =
                            media_candidate_rect(ui, remembered_vprev_size);
                        if !is_rect_near_viewport(
                            candidate_rect,
                            ui.clip_rect(),
                            LAZY_IMAGE_PRELOAD_MARGIN_PX,
                        ) {
                            let (rect, _) =
                                ui.allocate_exact_size(remembered_vprev_size, Sense::hover());
                            ui.painter().rect_filled(
                                rect,
                                CornerRadius::same(8),
                                palette.surface_subtle,
                            );
                        } else if let Some(prev_path) = preview_local_path
                            .as_deref()
                            .filter(|p| crate::media::is_non_empty_file(p))
                        {
                            let uri = file_uri(prev_path);
                            if let Ok(egui::load::TexturePoll::Ready { texture }) =
                                Image::new(&uri).load_for_size(ui.ctx(), preview_max)
                            {
                                if texture.size.x > 1.0 && texture.size.y > 1.0 {
                                    ui.ctx()
                                        .data_mut(|d| d.insert_temp(vprev_size_id, texture.size));
                                }
                            }
                            let resp = ui.add(
                                Image::new(uri)
                                    .fit_to_original_size(1.0)
                                    .max_width(preview_max.x)
                                    .max_height(preview_max.y)
                                    .corner_radius(CornerRadius::same(8)),
                            );
                            let rendered_size = resp.rect.size();
                            if rendered_size.x > 24.0 && rendered_size.y > 24.0 {
                                ui.ctx().data_mut(|d| {
                                    if d.get_temp::<egui::Vec2>(vprev_size_id).is_none() {
                                        d.insert_temp(vprev_size_id, rendered_size);
                                    }
                                });
                            }
                        } else {
                            if !media_id.is_empty()
                                && view_state
                                    .requested_media_keys
                                    .insert(format!("vprev:{media_id}"))
                            {
                                on_cmd(UiCommand::PrefetchMedia {
                                    message_id: media_id.clone(),
                                    kind: MediaKind::VideoPreview,
                                });
                            }
                            let placeholder_inner_w = (preview_max.x - 28.0).max(46.0);
                            Frame::new()
                                .fill(palette.surface_subtle)
                                .corner_radius(CornerRadius::same(8))
                                .inner_margin(Margin::symmetric(14, 22))
                                .show(ui, |ui| {
                                    ui.set_min_width(placeholder_inner_w.min(192.0));
                                    ui.set_max_width(placeholder_inner_w);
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

                        render_media_action_buttons(
                            ui,
                            &media_id,
                            MediaKind::Video,
                            None,
                            local_path.as_deref(),
                            "เปิดวิดีโอ",
                            "ดาวน์โหลดและเปิด",
                            download_states,
                            palette,
                            on_cmd,
                            on_toast,
                        );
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
            let inner_max = (max_bubble_w.clamp(96.0, 300.0) - 26.0).max(70.0);
            Frame::new()
                .fill(palette.card_bg)
                .stroke(Stroke::new(1.0_f32, palette.border))
                .corner_radius(CornerRadius::same(14))
                .inner_margin(Margin::symmetric(12, 10))
                .show(ui, |ui| {
                    ui.set_max_width(inner_max);
                    ui.horizontal_wrapped(|ui| {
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
                        render_media_action_buttons(
                            ui,
                            &media_id,
                            MediaKind::Audio,
                            None,
                            local_path.as_deref(),
                            "เล่นเสียง",
                            "ดาวน์โหลดและเล่น",
                            download_states,
                            palette,
                            on_cmd,
                            on_toast,
                        );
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
            let resolved_name = crate::media::resolve_display_file_name(
                &media_id,
                file_name,
                local_path.as_deref(),
            );
            let display_name = resolved_name.as_deref().unwrap_or("ไฟล์แนบ");
            let ext_full = resolved_name
                .as_deref()
                .and_then(crate::media::file_extension);
            let ext_badge = resolved_name
                .as_deref()
                .map(crate::media::file_extension_badge)
                .unwrap_or_else(|| "FILE".to_string());
            let subtitle = match (ext_full.as_deref(), *file_size) {
                (Some(ext), size) if size > 0 => format!("ไฟล์ {ext}  •  {}", format_file_size(size)),
                (Some(ext), _) => format!("ไฟล์ {ext}"),
                (None, size) if size > 0 => format!("ไฟล์  •  {}", format_file_size(size)),
                (None, _) => "ไฟล์แนบ".to_string(),
            };
            let inner_max = (max_bubble_w.clamp(96.0, 320.0) - 30.0).max(66.0);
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
                                ui.set_max_width(inner_max);
                                ui.vertical(|ui| {
                                    ui.horizontal(|ui| {
                                        ui.spacing_mut().item_spacing.x = 10.0;
                                        Frame::new()
                                            .fill(palette.surface_subtle)
                                            .stroke(Stroke::new(1.0_f32, palette.border))
                                            .corner_radius(CornerRadius::same(8))
                                            .show(ui, |ui| {
                                                let (badge_rect, _) = ui.allocate_exact_size(
                                                    vec2(42.0, 42.0),
                                                    Sense::hover(),
                                                );
                                                ui.put(
                                                    badge_rect,
                                                    Label::new(
                                                        RichText::new(&ext_badge)
                                                            .strong()
                                                            .size(11.0)
                                                            .color(palette.accent),
                                                    )
                                                    .selectable(false),
                                                );
                                            });
                                        ui.vertical(|ui| {
                                            ui.add(
                                                Label::new(
                                                    RichText::new(display_name)
                                                        .strong()
                                                        .color(palette.primary_text),
                                                )
                                                .wrap()
                                                .selectable(true),
                                            )
                                            .on_hover_text(display_name);
                                            ui.label(
                                                RichText::new(subtitle)
                                                    .small()
                                                    .color(palette.muted_text),
                                            );
                                        });
                                    });
                                    ui.add_space(6.0);
                                    render_media_action_buttons(
                                        ui,
                                        &media_id,
                                        MediaKind::File,
                                        resolved_name.as_deref(),
                                        local_path.as_deref(),
                                        "เปิดไฟล์",
                                        "ดาวน์โหลดและเปิด",
                                        download_states,
                                        palette,
                                        on_cmd,
                                        on_toast,
                                    );
                                });
                            });
                    },
                )
                .response;

            card_resp.context_menu(|ui| {
                render_message_context_menu(
                    ui,
                    msg,
                    copyable_text,
                    my_mid,
                    editor_id,
                    view_state,
                    emoji_cache,
                    palette,
                    preview_image,
                    on_cmd,
                    on_toast,
                );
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
            let inner_max = (max_bubble_w.clamp(96.0, 320.0) - 30.0).max(66.0);
            Frame::new()
                .fill(palette.card_bg)
                .stroke(Stroke::new(1.0_f32, palette.border))
                .corner_radius(CornerRadius::same(12))
                .inner_margin(Margin::symmetric(14, 10))
                .show(ui, |ui| {
                    ui.set_max_width(inner_max);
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
            let inner_max = (max_bubble_w.clamp(96.0, 300.0) - 26.0).max(70.0);
            Frame::new()
                .fill(palette.card_bg)
                .stroke(Stroke::new(1.0_f32, palette.border))
                .corner_radius(CornerRadius::same(12))
                .inner_margin(Margin::symmetric(12, 10))
                .show(ui, |ui| {
                    ui.set_max_width(inner_max);
                    ui.horizontal_wrapped(|ui| {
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
            let inner_max = (max_bubble_w.clamp(96.0, 300.0) - 26.0).max(70.0);
            Frame::new()
                .fill(palette.card_bg)
                .stroke(Stroke::new(1.0_f32, palette.border))
                .corner_radius(CornerRadius::same(12))
                .inner_margin(Margin::symmetric(12, 10))
                .show(ui, |ui| {
                    ui.set_max_width(inner_max);
                    ui.horizontal_wrapped(|ui| {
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
            let pad_x = f32::from(bubble_padding.left + bubble_padding.right);
            Frame::new()
                .fill(bubble_bg)
                .corner_radius(bubble_radius)
                .inner_margin(bubble_padding)
                .show(ui, |ui| {
                    ui.set_max_width((max_bubble_w - pad_x).max(60.0));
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
            }
            };
            let stack_align = if msg.is_outgoing {
                Align::Max
            } else {
                Align::Min
            };
            ui.with_layout(Layout::top_down(stack_align), |ui| {
                ui.set_max_width(max_bubble_w);
                render_inner(ui);
            });
        },
    );
    let body_resp = body_scope.response;
    body_resp.context_menu(|ui| {
        render_message_context_menu(
            ui,
            msg,
            copyable_text,
            my_mid,
            editor_id,
            view_state,
            emoji_cache,
            palette,
            preview_image,
            on_cmd,
            on_toast,
        );
    });
    body_resp.rect
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_text_and_urls_handles_thai_adjacent_and_trailing_punctuation() {
        let segs = split_text_and_urls("ดูเอกสารที่https://rust-lang.orgครับ และ https://docs.rs/egui.");
        assert_eq!(
            segs,
            vec![
                TextSegment::Plain("ดูเอกสารที่"),
                TextSegment::Url("https://rust-lang.org"),
                TextSegment::Plain("ครับ และ "),
                TextSegment::Url("https://docs.rs/egui"),
                TextSegment::Plain("."),
            ]
        );
    }

    #[test]
    fn split_text_and_urls_preserves_balanced_wikipedia_parens_and_trims_outer() {
        let segs = split_text_and_urls(
            "(ดู https://en.wikipedia.org/wiki/Rust_(programming_language))",
        );
        assert_eq!(
            segs,
            vec![
                TextSegment::Plain("(ดู "),
                TextSegment::Url("https://en.wikipedia.org/wiki/Rust_(programming_language)"),
                TextSegment::Plain(")"),
            ]
        );
    }

    #[test]
    fn split_text_and_urls_rejects_unsafe_schemes_and_empty_hosts() {
        let segs = split_text_and_urls("javascript:alert(1) file:///etc/passwd http:// https://.");
        assert_eq!(
            segs,
            vec![TextSegment::Plain(
                "javascript:alert(1) file:///etc/passwd http:// https://."
            )]
        );
    }

    #[test]
    fn split_text_and_urls_handles_multiple_urls_and_newlines() {
        let segs = split_text_and_urls("http://example.com/a?x=1&y=2!\nhttps://line.me/R/ti/p/abc,");
        assert_eq!(
            segs,
            vec![
                TextSegment::Url("http://example.com/a?x=1&y=2"),
                TextSegment::Plain("!\n"),
                TextSegment::Url("https://line.me/R/ti/p/abc"),
                TextSegment::Plain(","),
            ]
        );
    }

    #[test]
    fn compute_hover_actions_rect_places_beside_anchor_and_clamps_within_row() {
        let row_min_x = 20.0;
        let row_max_x = 520.0;

        // Outgoing with copy button (3 buttons => width = 3*26 + 2*2 + 6 = 88, height = 30)
        let body = Rect::from_min_max(pos2(360.0, 100.0), pos2(510.0, 144.0));
        let meta = Rect::from_min_max(pos2(310.0, 126.0), pos2(354.0, 144.0));
        let out_rect =
            compute_hover_actions_rect(body, Some(meta), row_min_x, row_max_x, true, true);
        assert_eq!(out_rect.width(), 88.0);
        assert_eq!(out_rect.height(), 30.0);
        // Placed to the left of meta.min.x (310.0) minus gap (6.0)
        assert_eq!(out_rect.max.x, 304.0);
        assert_eq!(out_rect.min.x, 216.0);
        // Bottom-aligned to body because body height (44) >= actions_h (30)
        assert_eq!(out_rect.max.y, 144.0);

        // Incoming without copy button (2 buttons => width = 2*26 + 1*2 + 6 = 60, height = 30)
        let in_body = Rect::from_min_max(pos2(30.0, 200.0), pos2(180.0, 220.0));
        let in_meta = Rect::from_min_max(pos2(186.0, 204.0), pos2(226.0, 220.0));
        let in_rect = compute_hover_actions_rect(
            in_body,
            Some(in_meta),
            row_min_x,
            row_max_x,
            false,
            false,
        );
        assert_eq!(in_rect.width(), 60.0);
        assert_eq!(in_rect.height(), 30.0);
        // Placed to the right of meta.max.x (226.0) plus gap (6.0)
        assert_eq!(in_rect.min.x, 232.0);
        // Vertically centered on short body (height 20 < 30)
        assert_eq!(in_rect.center().y, in_body.center().y);

        // Wide outgoing bubble clamps to row_min_x instead of overflowing left
        let wide_out = Rect::from_min_max(pos2(40.0, 300.0), pos2(510.0, 350.0));
        let clamped_out =
            compute_hover_actions_rect(wide_out, None, row_min_x, row_max_x, true, true);
        assert_eq!(clamped_out.min.x, row_min_x);
        assert!(clamped_out.max.x <= row_max_x);

        // Wide incoming bubble clamps to row_max_x instead of overflowing right
        let wide_in = Rect::from_min_max(pos2(30.0, 300.0), pos2(500.0, 350.0));
        let clamped_in =
            compute_hover_actions_rect(wide_in, None, row_min_x, row_max_x, false, true);
        assert_eq!(clamped_in.max.x, row_max_x);
        assert!(clamped_in.min.x >= row_min_x);
    }

    #[test]
    fn compute_reaction_bar_pos_prefers_above_and_flips_below_when_near_top() {
        let clip = Rect::from_min_max(pos2(10.0, 50.0), pos2(510.0, 650.0));
        let bar_size = REACTION_BAR_SIZE;

        // Room above => places above body, right-aligned for outgoing
        let body_mid = Rect::from_min_max(pos2(320.0, 200.0), pos2(490.0, 240.0));
        let pos_above = compute_reaction_bar_pos(body_mid, clip, true, bar_size);
        assert_eq!(pos_above.y, 200.0 - bar_size.y - 6.0);
        assert_eq!(pos_above.x, 490.0 - bar_size.x);

        // Near top of viewport => flips below body, left-aligned for incoming
        let body_top = Rect::from_min_max(pos2(24.0, 60.0), pos2(180.0, 100.0));
        let pos_below = compute_reaction_bar_pos(body_top, clip, false, bar_size);
        assert_eq!(pos_below.y, 100.0 + 6.0);
        assert_eq!(pos_below.x, 24.0);

        // Clamps horizontally inside clip rect with 6px margin
        let body_edge = Rect::from_min_max(pos2(0.0, 200.0), pos2(100.0, 240.0));
        let pos_clamped_left = compute_reaction_bar_pos(body_edge, clip, true, bar_size);
        assert_eq!(pos_clamped_left.x, clip.min.x + 6.0);
    }

    #[test]
    fn visible_image_rows_load_texture_in_both_directions() {
        for outgoing in [false, true] {
            let ctx = egui::Context::default();
            egui_extras::install_image_loaders(&ctx);
            let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("packaging/line-nux.png");
            let msg = ChatMessage {
                id: "photo".into(),
                chat_mid: "chat".into(),
                sender_mid: if outgoing { "me" } else { "peer" }.into(),
                sender_name: None,
                is_outgoing: outgoing,
                content: MessageContent::Image {
                    message_id: "photo".into(),
                    local_path: Some(path),
                },
                created_at: 1_700_000_000_000,
                is_e2ee: false,
                reply_to_message_id: None,
                is_unsent: false,
                reactions: vec![],
            };
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(800.0, 600.0))),
                ..Default::default()
            };
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
            loop {
                let output = ctx.run(input.clone(), |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        render_message_row(
                            ui,
                            &msg,
                            ChatType::User,
                            std::slice::from_ref(&msg),
                            &[],
                            Some("me"),
                            Id::new("editor"),
                            &mut ChatViewState::default(),
                            ChatDensity::Comfortable,
                            false,
                            false,
                            true,
                            false,
                            false,
                            420.0,
                            &HashMap::new(),
                            &HashMap::new(),
                            &LinePalette::for_theme(false),
                            &mut ColorEmojiCache::default(),
                            &mut ImagePreviewState::default(),
                            &mut |_| {},
                            &mut |_, _| {},
                        );
                    });
                });
                if output
                    .textures_delta
                    .set
                    .iter()
                    .any(|(id, _)| *id != egui::TextureId::default())
                {
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "visible photo was replaced by a placeholder, outgoing={outgoing}"
                );
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
    }

    #[test]
    fn render_message_row_layout_is_invariant_on_hover_and_reaction_picker() {
        let ctx = egui::Context::default();
        let palette = LinePalette::for_theme(false);
        let sticker_paths = HashMap::new();
        let editor_id = Id::new("test_editor");

        let outgoing = ChatMessage {
            id: "msg_out_1".to_string(),
            chat_mid: "chat_1".to_string(),
            sender_mid: "me".to_string(),
            sender_name: Some("Me".to_string()),
            is_outgoing: true,
            content: MessageContent::Text("สวัสดีครับ ทดสอบข้อความยาวพอประมาณ".to_string()),
            created_at: 1_700_000_000_000,
            is_e2ee: false,
            reply_to_message_id: None,
            is_unsent: false,
            reactions: Vec::new(),
        };
        let incoming = ChatMessage {
            id: "msg_in_1".to_string(),
            chat_mid: "chat_1".to_string(),
            sender_mid: "peer".to_string(),
            sender_name: Some("Peer".to_string()),
            is_outgoing: false,
            content: MessageContent::Text("รับทราบครับ ไม่ควรขยับเวลาชี้เมาส์".to_string()),
            created_at: 1_700_000_060_000,
            is_e2ee: false,
            reply_to_message_id: None,
            is_unsent: false,
            reactions: Vec::new(),
        };
        let all_messages = vec![outgoing.clone(), incoming.clone()];

        let mut view_state = ChatViewState::default();
        let mut emoji_cache = ColorEmojiCache::default();
        let mut preview_image = ImagePreviewState::default();

        let mut run_frame =
            |pointer_pos: Option<Pos2>, view_state: &mut ChatViewState| -> (Rect, Rect) {
                let mut raw_input = egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(800.0, 600.0))),
                    ..Default::default()
                };
                if let Some(p) = pointer_pos {
                    raw_input.events.push(egui::Event::PointerMoved(p));
                }
                let mut out_rect = Rect::NOTHING;
                let mut in_rect = Rect::NOTHING;
                let _ = ctx.run(raw_input, |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let mut on_cmd = |_cmd: UiCommand| {};
                        let mut on_toast = |_msg: String, _kind: ToastKind| {};
                        out_rect = render_message_row(
                            ui,
                            &outgoing,
                            ChatType::User,
                            &all_messages,
                            &[],
                            Some("me"),
                            editor_id,
                            view_state,
                            ChatDensity::Comfortable,
                            false,
                            false,
                            true,
                            false,
                            false,
                            420.0,
                            &sticker_paths,
                            &HashMap::new(),
                            &palette,
                            &mut emoji_cache,
                            &mut preview_image,
                            &mut on_cmd,
                            &mut on_toast,
                        );
                        ui.add_space(8.0);
                        in_rect = render_message_row(
                            ui,
                            &incoming,
                            ChatType::User,
                            &all_messages,
                            &[],
                            Some("me"),
                            editor_id,
                            view_state,
                            ChatDensity::Comfortable,
                            false,
                            true,
                            true,
                            false,
                            false,
                            420.0,
                            &sticker_paths,
                            &HashMap::new(),
                            &palette,
                            &mut emoji_cache,
                            &mut preview_image,
                            &mut on_cmd,
                            &mut on_toast,
                        );
                    });
                });
                (out_rect, in_rect)
            };

        // 1. Unhovered warm-up + steady pass
        let _ = run_frame(Some(pos2(0.0, 590.0)), &mut view_state);
        let (out_unhovered, in_unhovered) = run_frame(Some(pos2(0.0, 590.0)), &mut view_state);
        assert!(out_unhovered.is_positive());
        assert!(in_unhovered.is_positive());

        // 2. Hovered over outgoing row (hover actions overlay shown)
        let (out_hovered_1, in_hovered_1) =
            run_frame(Some(out_unhovered.center()), &mut view_state);
        assert_eq!(out_unhovered, out_hovered_1);
        assert_eq!(in_unhovered, in_hovered_1);

        // Hovered over incoming row (hover actions overlay shown)
        let (out_hovered_2, in_hovered_2) =
            run_frame(Some(in_unhovered.center()), &mut view_state);
        assert_eq!(out_unhovered, out_hovered_2);
        assert_eq!(in_unhovered, in_hovered_2);

        // 3. Reaction picker open on outgoing, then incoming
        view_state.reaction_picker_msg_id = Some(outgoing.id.clone());
        let (out_react_1, in_react_1) = run_frame(Some(out_unhovered.center()), &mut view_state);
        assert_eq!(out_unhovered, out_react_1);
        assert_eq!(in_unhovered, in_react_1);

        view_state.reaction_picker_msg_id = Some(incoming.id.clone());
        let (out_react_2, in_react_2) = run_frame(Some(in_unhovered.center()), &mut view_state);
        assert_eq!(out_unhovered, out_react_2);
        assert_eq!(in_unhovered, in_react_2);
    }

    #[test]
    fn file_card_renders_uncached_downloading_cached_and_stale_states() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let existing_file = tmp.path().join("doc.pdf");
        std::fs::write(&existing_file, b"pdf").expect("write file");
        let missing_file = tmp.path().join("deleted.pdf");

        let palette = LinePalette::for_theme(false);
        let editor_id = Id::new("file_card_editor");
        let sticker_paths = HashMap::new();

        let render_state = |local_path: Option<PathBuf>,
                            download_states: &HashMap<String, DownloadState>|
         -> egui::FullOutput {
            let msg = ChatMessage {
                id: "file_1".into(),
                chat_mid: "c1".into(),
                sender_mid: "u1".into(),
                sender_name: None,
                is_outgoing: false,
                content: MessageContent::File {
                    message_id: "file_1".into(),
                    file_name: "รายงานประจำปี.pdf".into(),
                    file_size: 2048,
                    local_path,
                },
                created_at: 1_700_000_000_000,
                is_e2ee: true,
                reply_to_message_id: None,
                is_unsent: false,
                reactions: vec![],
            };
            let ctx = egui::Context::default();
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(600.0, 400.0))),
                ..Default::default()
            };
            ctx.run(raw, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let _ = render_message_row(
                        ui,
                        &msg,
                        ChatType::User,
                        std::slice::from_ref(&msg),
                        &[],
                        Some("me"),
                        editor_id,
                        &mut ChatViewState::default(),
                        ChatDensity::Comfortable,
                        false,
                        false,
                        true,
                        false,
                        false,
                        360.0,
                        &sticker_paths,
                        download_states,
                        &palette,
                        &mut ColorEmojiCache::default(),
                        &mut ImagePreviewState::default(),
                        &mut |_| {},
                        &mut |_, _| {},
                    );
                });
            })
        };

        let collect_text = |output: &egui::FullOutput| -> String {
            let mut buf = String::new();
            for clipped in &output.shapes {
                if let egui::Shape::Text(ts) = &clipped.shape {
                    buf.push_str(&ts.galley.job.text);
                    buf.push(' ');
                }
            }
            buf
        };

        // 1. Uncached: shows download & save-as.
        let uncached = collect_text(&render_state(None, &HashMap::new()));
        assert!(uncached.contains("ดาวน์โหลดและเปิด"), "got: {uncached}");
        assert!(uncached.contains("บันทึกเป็น…"), "got: {uncached}");

        // 2. Downloading: shows progress status & cancel.
        let dl_map = HashMap::from([("file_1".to_string(), DownloadState::Downloading)]);
        let downloading = collect_text(&render_state(None, &dl_map));
        assert!(downloading.contains("กำลังดาวน์โหลด..."), "got: {downloading}");
        assert!(downloading.contains("ยกเลิก"), "got: {downloading}");

        // 3. Cached existing file: shows open & save-as.
        let cached = collect_text(&render_state(Some(existing_file), &HashMap::new()));
        assert!(cached.contains("เปิดไฟล์"), "got: {cached}");
        assert!(cached.contains("บันทึกเป็น…"), "got: {cached}");

        // 4. Stale deleted cache path: falls back to download & save-as.
        let stale = collect_text(&render_state(Some(missing_file), &HashMap::new()));
        assert!(stale.contains("ดาวน์โหลดและเปิด"), "got: {stale}");
        assert!(stale.contains("บันทึกเป็น…"), "got: {stale}");
    }

    #[test]
    fn file_card_renders_extension_badge_sanitizes_bidi_and_falls_back_to_cache_name() {
        let palette = LinePalette::for_theme(false);
        let editor_id = Id::new("file_card_ext_editor");
        let sticker_paths = HashMap::new();

        let render_msg = |msg: ChatMessage| -> String {
            let ctx = egui::Context::default();
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(600.0, 400.0))),
                ..Default::default()
            };
            let output = ctx.run(raw, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let _ = render_message_row(
                        ui,
                        &msg,
                        ChatType::User,
                        std::slice::from_ref(&msg),
                        &[],
                        Some("me"),
                        editor_id,
                        &mut ChatViewState::default(),
                        ChatDensity::Comfortable,
                        false,
                        false,
                        true,
                        false,
                        false,
                        360.0,
                        &sticker_paths,
                        &HashMap::new(),
                        &palette,
                        &mut ColorEmojiCache::default(),
                        &mut ImagePreviewState::default(),
                        &mut |_| {},
                        &mut |_, _| {},
                    );
                });
            });
            let mut buf = String::new();
            for clipped in &output.shapes {
                if let egui::Shape::Text(ts) = &clipped.shape {
                    buf.push_str(&ts.galley.job.text);
                    buf.push(' ');
                }
            }
            buf
        };

        let make_file_msg = |id: &str, name: &str, size: u64, local_path: Option<PathBuf>| {
            ChatMessage {
                id: id.into(),
                chat_mid: "c1".into(),
                sender_mid: "u1".into(),
                sender_name: None,
                is_outgoing: false,
                content: MessageContent::File {
                    message_id: id.into(),
                    file_name: name.into(),
                    file_size: size,
                    local_path,
                },
                created_at: 1_700_000_000_000,
                is_e2ee: true,
                reply_to_message_id: None,
                is_unsent: false,
                reactions: vec![],
            }
        };

        // Normal PDF with size
        let pdf = render_msg(make_file_msg("m_pdf", "รายงานประจำปี.pdf", 2048, None));
        assert!(pdf.contains("รายงานประจำปี.pdf"), "got: {pdf}");
        assert!(pdf.contains("PDF"), "got: {pdf}");
        assert!(pdf.contains("ไฟล์ PDF  •  2.0 KB"), "got: {pdf}");

        // >4-char extension: badge truncated to 4 chars ("JSON"), subtitle keeps full "JSONL"
        let jsonl = render_msg(make_file_msg("m_jsonl", "events.jsonl", 512, None));
        assert!(jsonl.contains("JSON"), "got: {jsonl}");
        assert!(jsonl.contains("ไฟล์ JSONL"), "got: {jsonl}");

        // No extension: badge falls back to "FILE"
        let no_ext = render_msg(make_file_msg("m_noext", "Makefile", 128, None));
        assert!(no_ext.contains("Makefile"), "got: {no_ext}");
        assert!(no_ext.contains("FILE"), "got: {no_ext}");

        // BiDi spoofed filename is sanitized (U+202E removed)
        let bidi = render_msg(make_file_msg("m_bidi", "invoice\u{202E}fdp.sh", 64, None));
        assert!(!bidi.contains('\u{202E}'), "got: {bidi}");
        assert!(bidi.contains("invoicefdp.sh"), "got: {bidi}");

        // Empty file_name falls back to cached path name with `{id}_` prefix stripped
        let fallback = render_msg(make_file_msg(
            "m_cache",
            "",
            0,
            Some(PathBuf::from("/tmp/m_cache_summary.docx")),
        ));
        assert!(fallback.contains("summary.docx"), "got: {fallback}");
        assert!(fallback.contains("DOCX"), "got: {fallback}");
        assert!(fallback.contains("ไฟล์ DOCX"), "got: {fallback}");
    }

    #[test]
    fn reply_quote_and_body_stack_vertically() {
        for is_outgoing in [false, true] {
            let ctx = egui::Context::default();
            let palette = LinePalette::for_theme(false);
            let sticker_paths = HashMap::new();
            let editor_id = Id::new("test_reply_editor");

            let original = ChatMessage {
                id: "orig_1".to_string(),
                chat_mid: "chat_1".to_string(),
                sender_mid: "peer".to_string(),
                sender_name: Some("Andaman Maurel".to_string()),
                is_outgoing: false,
                content: MessageContent::Text(
                    "ในส่วนของรายการนี้(P12164856083) สำเร็จครับ ผมส่งเรื่องปรับปรุงรายการแบบไม่ส่ง Call back เรียบร้อยครับ"
                        .to_string(),
                ),
                created_at: 1_700_000_000_000,
                is_e2ee: false,
                reply_to_message_id: None,
                is_unsent: false,
                reactions: Vec::new(),
            };
            let reply = ChatMessage {
                id: "reply_1".to_string(),
                chat_mid: "chat_1".to_string(),
                sender_mid: if is_outgoing {
                    "me".to_string()
                } else {
                    "peer".to_string()
                },
                sender_name: Some("FERN".to_string()),
                is_outgoing,
                content: MessageContent::Text("ขอบคุณภาพครับ".to_string()),
                created_at: 1_700_000_060_000,
                is_e2ee: false,
                reply_to_message_id: Some("orig_1".to_string()),
                is_unsent: false,
                reactions: Vec::new(),
            };
            let all_messages = vec![original.clone(), reply.clone()];

            let mut view_state = ChatViewState::default();
            let mut emoji_cache = ColorEmojiCache::default();
            let mut preview_image = ImagePreviewState::default();

            let mut texts: Vec<(String, Pos2)> = Vec::new();
            let mut bubble_rects: Vec<Rect> = Vec::new();
            let bubble_fill = if is_outgoing {
                palette.outgoing_bubble
            } else {
                palette.incoming_bubble
            };
            for _ in 0..2 {
                let raw_input = egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(800.0, 600.0))),
                    ..Default::default()
                };
                let output = ctx.run(raw_input, |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let mut on_cmd = |_cmd: UiCommand| {};
                        let mut on_toast = |_msg: String, _kind: ToastKind| {};
                        let _ = render_message_row(
                            ui,
                            &reply,
                            ChatType::User,
                            &all_messages,
                            &[],
                            Some("me"),
                            editor_id,
                            &mut view_state,
                            ChatDensity::Comfortable,
                            false,
                            true,
                            true,
                            false,
                            false,
                            420.0,
                            &sticker_paths,
                            &HashMap::new(),
                            &palette,
                            &mut emoji_cache,
                            &mut preview_image,
                            &mut on_cmd,
                            &mut on_toast,
                        );
                    });
                });
                texts.clear();
                bubble_rects.clear();
                for clipped in &output.shapes {
                    match &clipped.shape {
                        egui::epaint::Shape::Text(text_shape) => {
                            texts.push((text_shape.galley.text().to_string(), text_shape.pos));
                        }
                        egui::epaint::Shape::Rect(rect_shape)
                            if rect_shape.fill == bubble_fill =>
                        {
                            bubble_rects.push(rect_shape.rect);
                        }
                        _ => {}
                    }
                }
            }

            let (_, quote_pos) = texts
                .iter()
                .find(|(text, _)| text.starts_with("ในส่วนของรายการนี้"))
                .expect("reply quote preview should be rendered");
            let (_, body_pos) = texts
                .iter()
                .find(|(text, _)| text.contains("ขอบคุณภาพ"))
                .expect("reply body text should be rendered");

            // The quote chip must sit above the message text, not beside it.
            assert!(
                quote_pos.y < body_pos.y,
                "is_outgoing={is_outgoing}: quote preview y={} should be above body y={}",
                quote_pos.y,
                body_pos.y
            );

            let bubble_rect = bubble_rects
                .iter()
                .copied()
                .max_by(|a, b| {
                    (a.width() * a.height())
                        .partial_cmp(&(b.width() * b.height()))
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
                .expect("bubble background should be painted");

            // The body text must stay at the left edge of the bubble, not be squeezed
            // into a one-character-wide column or right-aligned inside the bubble.
            assert!(
                body_pos.x >= bubble_rect.min.x && body_pos.x - bubble_rect.min.x < 40.0,
                "is_outgoing={is_outgoing}: body text x={} should stay near bubble left edge {}",
                body_pos.x,
                bubble_rect.min.x
            );

            if is_outgoing {
                // Outgoing bubbles hug the right edge of the 800px test panel.
                assert!(
                    bubble_rect.max.x > 780.0,
                    "is_outgoing=true: bubble right edge {} should hug the row right edge",
                    bubble_rect.max.x
                );
            } else {
                // Incoming bubbles hug the left edge of the test panel.
                assert!(
                    bubble_rect.min.x < 30.0,
                    "is_outgoing=false: bubble left edge {} should hug the row left edge",
                    bubble_rect.min.x
                );
            }
        }
    }

    #[test]
    fn outgoing_text_bubbles_hug_right_edge_with_left_aligned_text() {
        for text in [
            "ครับ",
            "Patrick. 🌈 ร้านค้าขณะนี้ทาง It ขอข้อมูลรายละเอียดเพิ่มเติม รบกวนร้านค้าช่วยกรอบให้หน่อย เฉพาะสี highlight ครับ",
        ] {
            let ctx = egui::Context::default();
            let palette = LinePalette::for_theme(false);
            let sticker_paths = HashMap::new();
            let editor_id = Id::new("test_outgoing_editor");

            let msg = ChatMessage {
                id: "out_1".to_string(),
                chat_mid: "chat_1".to_string(),
                sender_mid: "me".to_string(),
                sender_name: Some("Me".to_string()),
                is_outgoing: true,
                content: MessageContent::Text(text.to_string()),
                created_at: 1_700_000_000_000,
                is_e2ee: false,
                reply_to_message_id: None,
                is_unsent: false,
                reactions: Vec::new(),
            };
            let all_messages = vec![msg.clone()];

            let mut view_state = ChatViewState::default();
            let mut emoji_cache = ColorEmojiCache::default();
            let mut preview_image = ImagePreviewState::default();

            let mut texts: Vec<(String, Pos2)> = Vec::new();
            let mut bubble_rects: Vec<Rect> = Vec::new();
            for _ in 0..2 {
                let raw_input = egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(800.0, 600.0))),
                    ..Default::default()
                };
                let output = ctx.run(raw_input, |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let mut on_cmd = |_cmd: UiCommand| {};
                        let mut on_toast = |_msg: String, _kind: ToastKind| {};
                        let _ = render_message_row(
                            ui,
                            &msg,
                            ChatType::User,
                            &all_messages,
                            &[],
                            Some("me"),
                            editor_id,
                            &mut view_state,
                            ChatDensity::Comfortable,
                            false,
                            false,
                            true,
                            false,
                            false,
                            420.0,
                            &sticker_paths,
                            &HashMap::new(),
                            &palette,
                            &mut emoji_cache,
                            &mut preview_image,
                            &mut on_cmd,
                            &mut on_toast,
                        );
                    });
                });
                texts.clear();
                bubble_rects.clear();
                for clipped in &output.shapes {
                    match &clipped.shape {
                        egui::epaint::Shape::Text(text_shape) => {
                            texts.push((text_shape.galley.text().to_string(), text_shape.pos));
                        }
                        egui::epaint::Shape::Rect(rect_shape)
                            if rect_shape.fill == palette.outgoing_bubble =>
                        {
                            bubble_rects.push(rect_shape.rect);
                        }
                        _ => {}
                    }
                }
            }

            let bubble_rect = bubble_rects
                .iter()
                .copied()
                .max_by(|a, b| {
                    (a.width() * a.height())
                        .partial_cmp(&(b.width() * b.height()))
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
                .expect("bubble background should be painted");
            let (_, text_pos) = texts
                .iter()
                .find(|(t, _)| !t.trim().is_empty())
                .expect("outgoing text should be rendered");

            assert!(
                bubble_rect.max.x > 780.0,
                "text {text:?}: bubble right edge {} should hug the row right edge",
                bubble_rect.max.x
            );
            assert!(
                bubble_rect.width() <= 420.0 + 28.0 + 2.0,
                "text {text:?}: bubble width {} should stay within max width",
                bubble_rect.width()
            );
            assert!(
                text_pos.x >= bubble_rect.min.x && text_pos.x - bubble_rect.min.x < 40.0,
                "text {text:?}: text x={} should stay near bubble left edge {}",
                text_pos.x,
                bubble_rect.min.x
            );
        }
    }
}
