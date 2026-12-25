use std::collections::HashSet;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

use chrono::Utc;
use egui::{
    vec2, Align, Align2, Button, Color32, Context, CornerRadius, CursorIcon, FontId, Frame, Grid,
    Id, Image, Key, Label, Layout, Margin, Modifiers, Rect, RichText, ScrollArea, Sense, Stroke,
    TextEdit, TopBottomPanel, Ui,
};
use tracing::warn;

use crate::domain::{
    ChatMessage, ChatSummary, ChatType, OutgoingAttachment, TextMentionSpan, UiCommand,
};
use crate::ui::emoji::ColorEmojiCache;
use crate::ui::file_uri;
use crate::ui::icons::{self, IconKind};
use crate::ui::theme::LinePalette;

use super::{format_file_size, is_valid_png_bytes, ChatViewState, StagedAttachment};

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
const MAX_CLIPBOARD_IMAGE_BYTES: usize = 25 * 1024 * 1024;
const CLIPBOARD_CMD_TIMEOUT: Duration = Duration::from_secs(5);
static CLIPBOARD_SEQ: AtomicU64 = AtomicU64::new(0);

/// Delete an ephemeral clipboard/screenshot file inside `images_dir` when cancelled or replaced.
pub(crate) fn cleanup_ephemeral_staged_file(path: &Path, images_dir: &Path) {
    if path.parent() != Some(images_dir) {
        return;
    }
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return;
    };
    if name.starts_with("clipboard_") || name.starts_with("screenshot_") {
        let _ = std::fs::remove_file(path);
    }
}

/// Insert `emoji` into `draft` at the character offset `char_idx`, returning the new cursor char index.
fn insert_at_char_idx(draft: &mut String, char_idx: usize, emoji: &str) -> usize {
    let clamped_chars = char_idx.min(draft.chars().count());
    let byte_idx = draft
        .char_indices()
        .nth(clamped_chars)
        .map(|(i, _)| i)
        .unwrap_or(draft.len());
    draft.insert_str(byte_idx, emoji);
    clamped_chars + emoji.chars().count()
}

fn read_clipboard_command_stdout(program: &str, args: &[&str]) -> Option<Vec<u8>> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let mut limited = Vec::new();
    let max_read = (MAX_CLIPBOARD_IMAGE_BYTES + 1) as u64;
    let reader_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let res = (&mut stdout).take(max_read).read_to_end(&mut buf);
        res.ok().map(|_| buf)
    });

    let deadline = Instant::now() + CLIPBOARD_CMD_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    if let Some(bytes) = reader_handle.join().ok().flatten() {
        limited = bytes;
    }
    let st = status?;
    if !st.success() || limited.len() > MAX_CLIPBOARD_IMAGE_BYTES || !is_valid_png_bytes(&limited) {
        return None;
    }
    Some(limited)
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct MentionCandidate {
    /// Mentioned user MID; `None` represents an `@All` mention.
    pub mid: Option<String>,
    /// Text inserted into the draft, e.g. `@Alice` or `@All`.
    pub display: String,
    /// Friendly label shown next to the display text in the suggestion list.
    pub label: String,
}

#[derive(Debug, Clone)]
struct ActiveMention {
    at_char: usize,
    cursor_char: usize,
    query: String,
}

/// Build mention suggestions from recent chat participants (and `@All` for groups/rooms).
pub(super) fn collect_mention_candidates(
    chat: &ChatSummary,
    messages: &[ChatMessage],
    my_mid: Option<&str>,
) -> Vec<MentionCandidate> {
    let mut candidates = Vec::new();
    let mut seen_mids = HashSet::new();

    if matches!(chat.chat_type, ChatType::Group | ChatType::Room) {
        candidates.push(MentionCandidate {
            mid: None,
            display: "@All".to_string(),
            label: "ทุกคนในแชท".to_string(),
        });
    }

    // For 1:1 chats offer the peer directly when their display name is known.
    if matches!(chat.chat_type, ChatType::User) && chat.chat_mid.starts_with('u') {
        let peer_name = chat.name.trim();
        if !peer_name.is_empty()
            && peer_name != chat.chat_mid
            && my_mid != Some(chat.chat_mid.as_str())
        {
            seen_mids.insert(chat.chat_mid.clone());
            candidates.push(MentionCandidate {
                mid: Some(chat.chat_mid.clone()),
                display: format!("@{peer_name}"),
                label: peer_name.to_string(),
            });
        }
    }

    for msg in messages.iter().rev() {
        if msg.is_outgoing {
            continue;
        }
        let mid = msg.sender_mid.trim();
        if mid.is_empty() || my_mid == Some(mid) || !seen_mids.insert(mid.to_string()) {
            continue;
        }
        let Some(name) = msg
            .sender_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let display = format!("@{name}");
        if candidates.iter().any(|c| c.display == display) {
            continue;
        }
        candidates.push(MentionCandidate {
            mid: Some(mid.to_string()),
            display,
            label: name.to_string(),
        });
        if candidates.len() >= 24 {
            break;
        }
    }

    candidates
}

fn active_mention_query(draft: &str, cursor_char: usize) -> Option<ActiveMention> {
    let chars: Vec<char> = draft.chars().collect();
    let cursor = cursor_char.min(chars.len());
    let mut at = None;
    let mut scanned = 0usize;
    for i in (0..cursor).rev() {
        let ch = chars[i];
        if ch == '@' {
            if i == 0 || chars[i - 1].is_whitespace() {
                at = Some(i);
            }
            break;
        }
        if ch.is_whitespace() || ch == '\n' {
            break;
        }
        scanned += 1;
        if scanned > 64 {
            return None;
        }
    }
    let at = at?;
    let query: String = chars[at + 1..cursor].iter().collect();
    Some(ActiveMention {
        at_char: at,
        cursor_char: cursor,
        query,
    })
}

fn mention_candidate_text(candidate: &MentionCandidate) -> String {
    if candidate.mid.is_none() {
        format!("{}  ({})", candidate.display, candidate.label)
    } else if candidate.display.trim_start_matches('@') == candidate.label {
        candidate.display.clone()
    } else {
        format!("{}  ·  {}", candidate.display, candidate.label)
    }
}

fn filter_mention_candidates(candidates: &[MentionCandidate], query: &str) -> Vec<usize> {
    let needle = query.trim().to_lowercase();
    candidates
        .iter()
        .enumerate()
        .filter(|(_, candidate)| {
            needle.is_empty()
                || candidate.label.to_lowercase().contains(&needle)
                || candidate.display.to_lowercase().contains(&needle)
        })
        .map(|(idx, _)| idx)
        .take(20)
        .collect()
}

fn apply_mention_to_draft(
    draft: &mut String,
    at_char: usize,
    cursor_char: usize,
    insert: &str,
) -> usize {
    let mut chars: Vec<char> = draft.chars().collect();
    let end = cursor_char.min(chars.len());
    let start = at_char.min(end);
    let replacement: Vec<char> = format!("{insert} ").chars().collect();
    let inserted_len = replacement.len();
    chars.splice(start..end, replacement);
    *draft = chars.into_iter().collect();
    start + inserted_len
}

/// Find `@DisplayName` occurrences in the outgoing text and convert them to LINE
/// UTF-16 mention spans.
pub(super) fn extract_text_mentions(
    text: &str,
    candidates: &[MentionCandidate],
) -> Vec<TextMentionSpan> {
    if candidates.is_empty() || text.is_empty() {
        return Vec::new();
    }

    let mut utf16_at_byte = vec![0usize; text.len() + 1];
    let mut utf16_pos = 0usize;
    for (byte_idx, ch) in text.char_indices() {
        utf16_at_byte[byte_idx] = utf16_pos;
        utf16_pos += ch.len_utf16();
    }
    utf16_at_byte[text.len()] = utf16_pos;

    let mut sorted: Vec<&MentionCandidate> = candidates.iter().collect();
    sorted.sort_by(|a, b| b.display.len().cmp(&a.display.len()));

    let mut mentions = Vec::new();
    let mut byte_idx = 0usize;
    while let Some(rel) = text[byte_idx..].find('@') {
        let at = byte_idx + rel;
        let boundary = at == 0
            || text[..at]
                .chars()
                .next_back()
                .is_some_and(char::is_whitespace);
        if boundary {
            let rest = &text[at..];
            let matched = sorted.iter().find_map(|candidate| {
                let prefix = rest.get(..candidate.display.len())?;
                prefix
                    .eq_ignore_ascii_case(&candidate.display)
                    .then_some((candidate, candidate.display.len()))
            });
            if let Some((candidate, len)) = matched {
                mentions.push(TextMentionSpan {
                    start_utf16: utf16_at_byte[at],
                    end_utf16: utf16_at_byte[at + len],
                    mid: candidate.mid.clone(),
                });
                byte_idx = at + len;
                continue;
            }
        }
        byte_idx = at + 1;
    }
    mentions
}

#[allow(clippy::too_many_arguments)]
pub(super) fn render_composer_panel(
    ui: &mut Ui,
    chat: &ChatSummary,
    view_state: &mut ChatViewState,
    palette: &LinePalette,
    draft: &mut String,
    mention_candidates: &[MentionCandidate],
    staged_attachments: &mut Vec<StagedAttachment>,
    sticker_picker_open: &mut bool,
    images_dir: &Path,
    file_picker_tx: &Sender<(String, StagedAttachment)>,
    on_cmd: &mut dyn FnMut(UiCommand),
) -> Id {
    let editor_id = Id::new(("chat_composer_input", &chat.chat_mid));
    let editor_focused = ui.memory(|m| m.has_focus(editor_id));
    let capsule_stroke = if editor_focused {
        Stroke::new(1.5_f32, palette.accent)
    } else {
        Stroke::new(1.0_f32, palette.border)
    };

    let composer_inner_w =
        (ui.available_width() - f32::from(COMPOSER_PANEL_PAD_X) * 2.0).max(200.0);
    let capsule_outer_w =
        (composer_inner_w - COMPOSER_TOOLBAR_W - COMPOSER_SEND_BTN_D - COMPOSER_ROW_GAP * 2.0)
            .max(64.0);
    let capsule_frame_pad_x =
        f32::from(COMPOSER_CAPSULE_PAD_X) * 2.0 + capsule_stroke.width * 2.0;
    let capsule_frame_pad_y =
        f32::from(COMPOSER_CAPSULE_PAD_Y) * 2.0 + capsule_stroke.width * 2.0;
    let capsule_inner_w = (capsule_outer_w - capsule_frame_pad_x).max(36.0);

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

            let can_enter_send_staged = !view_state.modal_open
                && !staged_attachments.is_empty()
                && draft.trim().is_empty()
                && !ui.ctx().wants_keyboard_input();

            // Non-blocking clipboard image paste (Ctrl+V when clipboard has no text payload).
            let paste_image_triggered = !view_state.modal_open
                && editor_focused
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

            // Active @mention suggestion state (based on the current caret position).
            // Keep it active even if the TextEdit momentarily loses focus when the
            // user presses the mouse on a suggestion row, so the click can complete.
            let cursor_char = egui::widgets::text_edit::TextEditState::load(ui.ctx(), editor_id)
                .and_then(|state| state.cursor.char_range())
                .map(|range| range.primary.index)
                .unwrap_or_else(|| draft.chars().count());
            let active_mention = if view_state.mention_dismissed {
                None
            } else {
                active_mention_query(draft, cursor_char)
            };
            let filtered_mentions = active_mention
                .as_ref()
                .map(|am| filter_mention_candidates(mention_candidates, &am.query))
                .unwrap_or_default();
            let mut mention_popup_open = active_mention.is_some() && !filtered_mentions.is_empty();

            let mut mention_selection: Option<usize> = None;
            if mention_popup_open {
                let len = filtered_mentions.len();
                let mut selected = view_state.mention_selected_idx.min(len - 1);
                if ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::ArrowDown)) {
                    selected = (selected + 1) % len;
                }
                if ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::ArrowUp)) {
                    selected = (selected + len - 1) % len;
                }
                view_state.mention_selected_idx = selected;
                let accept = ui.input_mut(|i| {
                    i.consume_key(Modifiers::NONE, Key::Enter)
                        || i.consume_key(Modifiers::NONE, Key::Tab)
                });
                if accept {
                    mention_selection = Some(filtered_mentions[selected]);
                }
            }
            if let (Some(am), Some(candidate_idx)) = (active_mention.as_ref(), mention_selection) {
                let candidate = &mention_candidates[candidate_idx];
                let new_cursor =
                    apply_mention_to_draft(draft, am.at_char, am.cursor_char, &candidate.display);
                if let Some(mut state) =
                    egui::widgets::text_edit::TextEditState::load(ui.ctx(), editor_id)
                {
                    state
                        .cursor
                        .set_char_range(Some(egui::text::CCursorRange::one(
                            egui::text::CCursor::new(new_cursor),
                        )));
                    state.store(ui.ctx(), editor_id);
                }
                view_state.mention_selected_idx = 0;
                view_state.mention_dismissed = false;
                mention_popup_open = false;
                ui.memory_mut(|m| m.request_focus(editor_id));
                ui.ctx().request_repaint();
            }

            // Consume plain Enter before TextEdit processes it so Enter sends without inserting '\n'.
            let send_via_enter = !view_state.modal_open
                && (editor_focused || can_enter_send_staged)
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

                            // Paperclip: non-blocking general file dialog (multiple files)
                            if icons::icon_button(
                                ui,
                                IconKind::Paperclip,
                                34.0,
                                18.0,
                                "แนบไฟล์ (เลือกได้หลายไฟล์)",
                                false,
                                palette,
                            )
                            .clicked()
                            {
                                let tx = file_picker_tx.clone();
                                let chat_mid = chat.chat_mid.clone();
                                let ctx = ui.ctx().clone();
                                std::thread::spawn(move || {
                                    if let Some(paths) = rfd::FileDialog::new().pick_files() {
                                        for path in paths {
                                            let _ = tx.send((
                                                chat_mid.clone(),
                                                StagedAttachment::File(path),
                                            ));
                                        }
                                        ctx.request_repaint();
                                    }
                                });
                            }

                            // Image: non-blocking image file dialog (multiple images)
                            if icons::icon_button(
                                ui,
                                IconKind::Image,
                                34.0,
                                18.0,
                                "ส่งรูปภาพ (เลือกได้หลายรูป)",
                                false,
                                palette,
                            )
                            .clicked()
                            {
                                let tx = file_picker_tx.clone();
                                let chat_mid = chat.chat_mid.clone();
                                let ctx = ui.ctx().clone();
                                std::thread::spawn(move || {
                                    if let Some(paths) = rfd::FileDialog::new()
                                        .add_filter("Images", &["png", "jpg", "jpeg", "webp"])
                                        .pick_files()
                                    {
                                        for path in paths {
                                            let _ = tx.send((
                                                chat_mid.clone(),
                                                StagedAttachment::from_path(path),
                                            ));
                                        }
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
                        view_state.mention_dismissed = false;
                        view_state.mention_selected_idx = 0;
                    }
                    if !editor_resp.clicked()
                        && ui.input(|i| {
                            i.pointer.primary_clicked()
                                && i.pointer
                                    .interact_pos()
                                    .is_some_and(|pos| capsule_rect.contains(pos))
                        })
                    {
                        view_state.mention_dismissed = false;
                        ui.memory_mut(|m| m.request_focus(editor_id));
                    }

                    // @mention suggestion popup above the composer input.
                    let mention_row_h = 30.0_f32;
                    let mention_len = filtered_mentions.len();
                    let mention_visible_rows = mention_len.min(6) as f32;
                    let mention_row_font = FontId::proportional(13.5);
                    let max_mention_text_w = filtered_mentions
                        .iter()
                        .map(|idx| {
                            let text = mention_candidate_text(&mention_candidates[*idx]);
                            ui.fonts(|fonts| {
                                fonts
                                    .layout_no_wrap(
                                        text,
                                        mention_row_font.clone(),
                                        Color32::WHITE,
                                    )
                                    .size()
                                    .x
                            })
                        })
                        .fold(0.0_f32, f32::max);
                    let mention_popup_w = (max_mention_text_w + 34.0)
                        .clamp(160.0, 360.0)
                        .min(capsule_rect.width().max(160.0));
                    let mention_popup_h = mention_visible_rows * mention_row_h + 12.0;
                    let mention_popup_pos = egui::pos2(
                        capsule_rect.left(),
                        (capsule_rect.top() - mention_popup_h - 6.0).max(8.0),
                    );
                    let mention_popup_rect =
                        Rect::from_min_size(mention_popup_pos, vec2(mention_popup_w, mention_popup_h));
                    if mention_popup_open {
                        let clicked_outside = ui.input(|i| {
                            i.pointer.any_click()
                                && i.pointer.interact_pos().is_some_and(|pos| {
                                    !mention_popup_rect.contains(pos)
                                        && !capsule_rect.contains(pos)
                                })
                        });
                        if clicked_outside
                            || ui.input_mut(|i| {
                                i.consume_key(Modifiers::NONE, Key::Escape)
                            })
                        {
                            view_state.mention_dismissed = true;
                            mention_popup_open = false;
                        }
                    }
                    if mention_popup_open {
                        let selected = view_state
                            .mention_selected_idx
                            .min(mention_len.saturating_sub(1));
                        let mut clicked_candidate: Option<usize> = None;
                        // Include the popup size in the area id: egui reuses the cached
                        // area size as the next frame's max_rect, so a new id whenever the
                        // list resizes guarantees the popup is never clipped to an older
                        // smaller height.
                        let popup_area_id = Id::new((
                            "mention_popup",
                            &chat.chat_mid,
                            mention_popup_w.to_bits(),
                            mention_popup_h.to_bits(),
                        ));
                        egui::Area::new(popup_area_id)
                            .order(egui::Order::Foreground)
                            .fixed_pos(mention_popup_pos)
                            .constrain(false)
                            .default_size(vec2(mention_popup_w, mention_popup_h))
                            .show(ui.ctx(), |ui| {
                                Frame::new()
                                    .fill(palette.card_bg)
                                    .stroke(Stroke::new(1.0_f32, palette.border))
                                    .corner_radius(CornerRadius::same(10))
                                    .inner_margin(Margin::same(5))
                                    .show(ui, |ui| {
                                        ui.set_width((mention_popup_w - 12.0).max(180.0));
                                        ScrollArea::vertical()
                                            .id_salt(("mention_popup_scroll", &chat.chat_mid))
                                            .max_height(mention_visible_rows * mention_row_h)
                                            .show(ui, |ui| {
                                                for (row_idx, candidate_idx) in
                                                    filtered_mentions.iter().enumerate()
                                                {
                                                    let candidate =
                                                        &mention_candidates[*candidate_idx];
                                                    let is_selected = row_idx == selected;
                                                    let text = mention_candidate_text(candidate);
                                                    let (row_rect, resp) = ui.allocate_exact_size(
                                                        vec2(
                                                            ui.available_width(),
                                                            mention_row_h - 2.0,
                                                        ),
                                                        Sense::click(),
                                                    );
                                                    let resp = resp
                                                        .on_hover_cursor(CursorIcon::PointingHand);
                                                    let fill = if is_selected {
                                                        palette.selected_chat_bg
                                                    } else if resp.hovered() {
                                                        palette.hover_chat_bg
                                                    } else {
                                                        Color32::TRANSPARENT
                                                    };
                                                    if fill != Color32::TRANSPARENT {
                                                        ui.painter().rect_filled(
                                                            row_rect,
                                                            CornerRadius::same(6),
                                                            fill,
                                                        );
                                                    }
                                                    ui.painter().text(
                                                        egui::pos2(
                                                            row_rect.left() + 10.0,
                                                            row_rect.center().y,
                                                        ),
                                                        Align2::LEFT_CENTER,
                                                        text,
                                                        mention_row_font.clone(),
                                                        palette.primary_text,
                                                    );
                                                    if resp.hovered() {
                                                        view_state.mention_selected_idx = row_idx;
                                                    }
                                                    if resp.clicked() {
                                                        clicked_candidate = Some(*candidate_idx);
                                                    }
                                                }
                                            });
                                    });
                            });
                        if let Some(candidate_idx) = clicked_candidate {
                            if let Some(am) = active_mention.as_ref() {
                                let candidate = &mention_candidates[candidate_idx];
                                let new_cursor = apply_mention_to_draft(
                                    draft,
                                    am.at_char,
                                    am.cursor_char,
                                    &candidate.display,
                                );
                                if let Some(mut state) =
                                    egui::widgets::text_edit::TextEditState::load(
                                        ui.ctx(),
                                        editor_id,
                                    )
                                {
                                    state.cursor.set_char_range(Some(
                                        egui::text::CCursorRange::one(egui::text::CCursor::new(
                                            new_cursor,
                                        )),
                                    ));
                                    state.store(ui.ctx(), editor_id);
                                }
                                view_state.mention_selected_idx = 0;
                                view_state.mention_dismissed = false;
                                ui.memory_mut(|m| m.request_focus(editor_id));
                                ui.ctx().request_repaint();
                            }
                        }
                    }

                    // Right circular Paper Plane Send Button (42x42)
                    let can_send = !draft.trim().is_empty() || !staged_attachments.is_empty();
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
            if trigger_send && (!draft.trim().is_empty() || !staged_attachments.is_empty()) {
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
                    let reply_to_message_id = view_state.reply_target_id.take();
                    let mentions = extract_text_mentions(&text, mention_candidates);
                    view_state.mention_selected_idx = 0;
                    on_cmd(UiCommand::SendText {
                        chat_mid: chat.chat_mid.clone(),
                        text,
                        reply_to_message_id,
                        mentions,
                    });
                }
                if !staged_attachments.is_empty() {
                    let items: Vec<OutgoingAttachment> = std::mem::take(staged_attachments)
                        .into_iter()
                        .map(|att| match att {
                            StagedAttachment::Image(file_path) => {
                                OutgoingAttachment::Image(file_path)
                            }
                            StagedAttachment::File(file_path) => {
                                OutgoingAttachment::File(file_path)
                            }
                        })
                        .collect();
                    if !items.is_empty() {
                        on_cmd(UiCommand::SendAttachments {
                            chat_mid: chat.chat_mid.clone(),
                            items,
                        });
                    }
                }
            }
        });

    editor_id
}

pub(super) fn render_reply_preview_bar(
    ui: &mut Ui,
    messages: &[ChatMessage],
    view_state: &mut ChatViewState,
    palette: &LinePalette,
) {
    let Some(reply_id) = view_state.reply_target_id.clone() else {
        return;
    };

    let target = messages.iter().find(|m| m.id == reply_id);
    let sender_label = match target {
        Some(m) if m.is_outgoing => "คุณ".to_string(),
        Some(m) => m
            .sender_name
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(&m.sender_mid)
            .to_string(),
        None => "ข้อความต้นทาง".to_string(),
    };
    let preview_text = match target {
        Some(m) if m.is_unsent => "ยกเลิกข้อความแล้ว".to_string(),
        Some(m) => m
            .content
            .preview_text()
            .replace(['\r', '\n'], " ")
            .trim()
            .to_string(),
        None => "ข้อความต้นทาง".to_string(),
    };

    let mut cancel_reply = false;
    TopBottomPanel::bottom("chat_reply_preview_bar")
        .exact_height(46.0)
        .frame(
            Frame::new()
                .fill(palette.surface_subtle)
                .inner_margin(Margin::symmetric(14, 6)),
        )
        .show_inside(ui, |ui| {
            let bar_rect = ui.max_rect().expand2(vec2(14.0, 6.0));
            ui.painter().hline(
                bar_rect.x_range(),
                bar_rect.min.y + 0.5,
                Stroke::new(1.0_f32, palette.border),
            );

            ui.horizontal_centered(|ui| {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if icons::icon_button(
                        ui,
                        IconKind::Close,
                        26.0,
                        13.0,
                        "ยกเลิกการตอบกลับ (Esc)",
                        false,
                        palette,
                    )
                    .clicked()
                    {
                        cancel_reply = true;
                    }

                    ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        let (accent_rect, _) =
                            ui.allocate_exact_size(vec2(3.0, 30.0), Sense::hover());
                        ui.painter().rect_filled(
                            accent_rect,
                            CornerRadius::same(2),
                            palette.accent,
                        );

                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing.y = 1.0;
                            ui.add(
                                Label::new(
                                    RichText::new(format!("ตอบกลับ {sender_label}"))
                                        .size(11.5)
                                        .strong()
                                        .color(palette.accent),
                                )
                                .truncate(),
                            );
                            ui.add(
                                Label::new(
                                    RichText::new(preview_text)
                                        .size(12.0)
                                        .color(palette.muted_text),
                                )
                                .truncate(),
                            );
                        });
                    });
                });
            });
        });

    if cancel_reply {
        view_state.reply_target_id = None;
    }
}

pub(super) fn render_staged_attachment_strip(
    ui: &mut Ui,
    chat_mid: &str,
    staged_attachments: &mut Vec<StagedAttachment>,
    images_dir: &Path,
    palette: &LinePalette,
    on_cmd: &mut dyn FnMut(UiCommand),
) {
    if staged_attachments.is_empty() {
        return;
    }

    let mut send_all = false;
    let mut cancel_all = false;
    let mut remove_idx: Option<usize> = None;

    TopBottomPanel::bottom("chat_staged_attachment_bar")
        .frame(
            Frame::new()
                .fill(palette.surface_subtle)
                .inner_margin(Margin::symmetric(12, 8))
                .stroke(Stroke::new(1.0_f32, palette.border)),
        )
        .show_inside(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(format!("ไฟล์แนบ {} รายการ", staged_attachments.len()))
                        .strong()
                        .color(palette.primary_text),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.button("ยกเลิกทั้งหมด").clicked() {
                        cancel_all = true;
                    }
                    let label = if staged_attachments.len() > 1 {
                        "ส่งทั้งหมด"
                    } else {
                        "ส่งไฟล์แนบ"
                    };
                    let send_btn = Button::new(
                        RichText::new(label).strong().color(palette.on_accent),
                    )
                    .fill(palette.accent);
                    if ui.add(send_btn).clicked() {
                        send_all = true;
                    }
                });
            });
            ui.add_space(6.0);

            ScrollArea::horizontal()
                .id_salt(("staged_attachment_scroll", chat_mid))
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        for (idx, staged) in staged_attachments.iter().enumerate() {
                            let is_image = matches!(staged, StagedAttachment::Image(_));
                            let path = staged.path();
                            let raw_name = path
                                .file_name()
                                .map(|n| n.to_string_lossy().into_owned())
                                .unwrap_or_else(|| {
                                    if is_image {
                                        "image".to_string()
                                    } else {
                                        "file".to_string()
                                    }
                                });
                            let file_name = crate::media::display_file_name(&raw_name)
                                .unwrap_or_else(|| raw_name.clone());
                            Frame::new()
                                .fill(palette.card_bg)
                                .stroke(Stroke::new(1.0_f32, palette.border))
                                .corner_radius(CornerRadius::same(10))
                                .inner_margin(Margin::symmetric(8, 6))
                                .show(ui, |ui| {
                                    ui.horizontal(|ui| {
                                        ui.spacing_mut().item_spacing.x = 8.0;
                                        if is_image {
                                            ui.add(
                                                Image::new(file_uri(path))
                                                    .fit_to_exact_size(vec2(44.0, 44.0))
                                                    .corner_radius(CornerRadius::same(6)),
                                            );
                                        } else {
                                            let ext_badge =
                                                crate::media::file_extension_badge(&file_name);
                                            Frame::new()
                                                .fill(palette.surface_subtle)
                                                .stroke(Stroke::new(1.0_f32, palette.border))
                                                .corner_radius(CornerRadius::same(6))
                                                .show(ui, |ui| {
                                                    let (badge_rect, _) = ui.allocate_exact_size(
                                                        vec2(44.0, 44.0),
                                                        Sense::hover(),
                                                    );
                                                    ui.painter().text(
                                                        badge_rect.center(),
                                                        Align2::CENTER_CENTER,
                                                        ext_badge,
                                                        FontId::proportional(12.0),
                                                        palette.accent,
                                                    );
                                                });
                                        }

                                        ui.vertical(|ui| {
                                            ui.scope(|ui| {
                                                ui.set_max_width(140.0);
                                                ui.add(
                                                    Label::new(
                                                        RichText::new(&file_name)
                                                            .strong()
                                                            .color(palette.primary_text),
                                                    )
                                                    .truncate(),
                                                )
                                                .on_hover_text(&raw_name);
                                            });
                                            let size = std::fs::metadata(path)
                                                .map(|m| format_file_size(m.len()))
                                                .unwrap_or_default();
                                            let subtitle = if is_image {
                                                format!("รูปภาพ  •  {size}")
                                            } else {
                                                let ext_prefix =
                                                    crate::media::file_extension(&file_name)
                                                        .map(|ext| format!("ไฟล์ {ext}  •  "))
                                                        .unwrap_or_default();
                                                format!("{ext_prefix}{size}")
                                            };
                                            ui.label(
                                                RichText::new(subtitle)
                                                    .small()
                                                    .color(palette.muted_text),
                                            );
                                        });

                                        if icons::icon_button(
                                            ui,
                                            IconKind::Close,
                                            22.0,
                                            11.0,
                                            "เอาไฟล์นี้ออกจากรายการ",
                                            false,
                                            palette,
                                        )
                                        .clicked()
                                        {
                                            remove_idx = Some(idx);
                                        }
                                    });
                                });
                        }
                    });
                });
        });

    if let Some(idx) = remove_idx {
        if idx < staged_attachments.len() {
            let removed = staged_attachments.remove(idx);
            cleanup_ephemeral_staged_file(removed.path(), images_dir);
        }
    } else if cancel_all {
        for att in staged_attachments.drain(..) {
            cleanup_ephemeral_staged_file(att.path(), images_dir);
        }
    } else if send_all {
        let items: Vec<OutgoingAttachment> = std::mem::take(staged_attachments)
            .into_iter()
            .map(|att| match att {
                StagedAttachment::Image(file_path) => OutgoingAttachment::Image(file_path),
                StagedAttachment::File(file_path) => OutgoingAttachment::File(file_path),
            })
            .collect();
        if !items.is_empty() {
            on_cmd(UiCommand::SendAttachments {
                chat_mid: chat_mid.to_string(),
                items,
            });
        }
    }
}

#[cfg(target_os = "macos")]
fn read_clipboard_image_png() -> Option<Vec<u8>> {
    // Primary: ask AppleScript for the PNG clipboard flavor and write it to a temp file.
    let tmp = std::env::temp_dir().join(format!(
        "line_nux_clipboard_{}.png",
        std::process::id()
    ));
    let script = r#"on run argv
set outPath to item 1 of argv
try
  set pngData to the clipboard as «class PNGf»
on error
  return 1
end try
try
  set f to open for access (POSIX file outPath) with write permission
  set eof of f to 0
  write pngData to f
  close access f
on error
  try
    close access file outPath
  end try
  return 2
end try
return 0
end run"#;
    let ok = Command::new("osascript")
        .arg("-e")
        .arg(script)
        .arg(&tmp)
        .status()
        .ok()
        .is_some_and(|status| status.success());
    let bytes = if ok {
        std::fs::read(&tmp)
            .ok()
            .filter(|b| is_valid_png_bytes(b))
    } else {
        None
    };
    let _ = std::fs::remove_file(&tmp);
    if bytes.is_some() {
        return bytes;
    }

    // Fallback: optional `pngpaste` Homebrew utility if installed.
    Command::new("pngpaste")
        .arg("-")
        .output()
        .ok()
        .filter(|out| out.status.success() && is_valid_png_bytes(&out.stdout))
        .map(|out| out.stdout)
}

pub(super) fn spawn_clipboard_image_paste(
    chat_mid: String,
    images_dir: PathBuf,
    tx: Sender<(String, StagedAttachment)>,
    ctx: Context,
) {
    std::thread::spawn(move || {
        #[cfg(target_os = "linux")]
        let png_bytes =
            read_clipboard_command_stdout("wl-paste", &["--no-newline", "--type", "image/png"])
                .or_else(|| {
                    read_clipboard_command_stdout(
                        "xclip",
                        &["-selection", "clipboard", "-t", "image/png", "-o"],
                    )
                });
        #[cfg(target_os = "macos")]
        let png_bytes = read_clipboard_image_png();
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        let png_bytes: Option<Vec<u8>> = None;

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
        let pid = std::process::id();
        let seq = CLIPBOARD_SEQ.fetch_add(1, Ordering::Relaxed);
        let file_name = format!("clipboard_{now_ms}_{pid}_{seq}.png");
        let file_path = images_dir.join(&file_name);
        let tmp_path = images_dir.join(format!(".{file_name}.tmp"));
        if let Err(err) = std::fs::write(&tmp_path, &bytes) {
            warn!(
                "Failed to write temp clipboard PNG {}: {err}",
                tmp_path.display()
            );
            return;
        }
        if let Err(err) = std::fs::rename(&tmp_path, &file_path) {
            let _ = std::fs::remove_file(&tmp_path);
            warn!(
                "Failed to rename clipboard PNG {} to {}: {err}",
                tmp_path.display(),
                file_path.display()
            );
            return;
        }
        let _ = tx.send((chat_mid, StagedAttachment::Image(file_path)));
        ctx.request_repaint();
    });
}

pub(super) fn render_emoji_picker_drawer(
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
        let existing_state = egui::widgets::text_edit::TextEditState::load(ui.ctx(), editor_id);
        let cursor_idx = existing_state
            .as_ref()
            .and_then(|s| s.cursor.char_range())
            .map(|r| r.primary.index)
            .unwrap_or_else(|| draft.chars().count());
        let next_cursor = insert_at_char_idx(draft, cursor_idx, em);
        if let Some(mut state) = existing_state {
            state
                .cursor
                .set_char_range(Some(egui::text::CCursorRange::one(
                    egui::text::CCursor::new(next_cursor),
                )));
            state.store(ui.ctx(), editor_id);
        }
        ui.memory_mut(|m| m.request_focus(editor_id));
        ui.ctx().request_repaint();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::MessageContent;
use super::*;

    #[test]
    fn insert_at_char_idx_handles_thai_and_emoji_boundaries() {
        let mut draft = "สวัสดีครับ".to_string();
        let next = insert_at_char_idx(&mut draft, 6, "🦀");
        assert_eq!(draft, "สวัสดี🦀ครับ");
        assert_eq!(next, 7);

        let next2 = insert_at_char_idx(&mut draft, 999, "!");
        assert_eq!(draft, "สวัสดี🦀ครับ!");
        assert_eq!(next2, draft.chars().count());
    }

    fn chat(mid: &str, name: &str, chat_type: ChatType) -> ChatSummary {
        ChatSummary {
            chat_mid: mid.to_string(),
            name: name.to_string(),
            chat_type,
            avatar_url: None,
            avatar_local_path: None,
            last_message_preview: String::new(),
            last_message_at: 0,
            unread_count: 0,
            is_e2ee_enabled: false,
            is_muted: false,
            is_favorite: false,
        }
    }

    fn msg(mid: &str, sender_mid: &str, sender_name: Option<&str>) -> ChatMessage {
        ChatMessage {
            id: format!("m_{mid}"),
            chat_mid: "u_raw".to_string(),
            sender_mid: sender_mid.to_string(),
            sender_name: sender_name.map(str::to_string),
            is_outgoing: false,
            content: MessageContent::Text("hello".to_string()),
            created_at: 0,
            is_e2ee: false,
            reply_to_message_id: None,
            is_unsent: false,
            reactions: Vec::new(),
        }
    }

    #[test]
    fn mention_query_detects_at_token_and_filters_candidates() {
        let direct = chat("u_raw", "Rawinn", ChatType::User);
        let messages = vec![msg("1", "u_raw", Some("Rawinn"))];
        let candidates = collect_mention_candidates(&direct, &messages, Some("u_me"));
        assert!(!candidates.is_empty());
        let am = active_mention_query("@Raw", 4).expect("active mention");
        assert_eq!(am.at_char, 0);
        assert_eq!(am.query, "Raw");
        assert_eq!(filter_mention_candidates(&candidates, &am.query), vec![0]);
        // Emails/words containing @ are not treated as mentions.
        assert!(active_mention_query("a@b", 3).is_none());
        assert!(active_mention_query("@Raw hello", 10).is_none());
    }

    #[test]
    fn mention_popup_stays_above_composer_after_list_grows() {
        let ctx = egui::Context::default();
        let group = chat("c_group", "Group", ChatType::Group);
        let mut messages = vec![msg("1", "u_andaman", Some("Andaman Maurel"))];
        for idx in 0..8 {
            messages.push(msg(
                &format!("extra_{idx}"),
                &format!("u_extra_{idx}"),
                Some(&format!("Member {idx}")),
            ));
        }
        let many_candidates = collect_mention_candidates(&group, &messages, Some("u_me"));
        let few_candidates: Vec<MentionCandidate> = many_candidates
            .iter()
            .filter(|c| c.mid.is_none() || c.display == "@Andaman Maurel")
            .cloned()
            .collect();
        let palette = LinePalette::for_theme(false);
        let mut draft = "@".to_string();
        let mut view_state = ChatViewState::default();
        let mut staged: Vec<StagedAttachment> = Vec::new();
        let mut sticker_open = false;
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut cmds: Vec<UiCommand> = Vec::new();
        let mut texts: Vec<(String, egui::Pos2)> = Vec::new();
        let mut popup_rects: Vec<Rect> = Vec::new();

        // Reproduce selecting a mention (short 2-row list), removing it, then reopening
        // the full 6-row list. The area must not stay clipped to the old small height.
        for (frame, candidates) in [&few_candidates, &few_candidates]
            .into_iter()
            .chain([&many_candidates, &many_candidates])
            .enumerate()
        {
            let raw_input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(
                    egui::pos2(0.0, 0.0),
                    vec2(800.0, 300.0),
                )),
                ..Default::default()
            };
            let output = ctx.run(raw_input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    render_composer_panel(
                        ui,
                        &group,
                        &mut view_state,
                        &palette,
                        &mut draft,
                        candidates,
                        &mut staged,
                        &mut sticker_open,
                        Path::new("/tmp"),
                        &tx,
                        &mut |cmd| cmds.push(cmd),
                    );
                });
            });
            if frame >= 2 {
                texts.clear();
                popup_rects.clear();
                for clipped in &output.shapes {
                    match &clipped.shape {
                        egui::epaint::Shape::Text(ts) => {
                            texts.push((ts.galley.text().to_string(), ts.pos));
                        }
                        egui::epaint::Shape::Rect(rs) if rs.rect.width() < 420.0 => {
                            popup_rects.push(rs.rect);
                        }
                        _ => {}
                    }
                }
            }
        }
        let (_, comp_pos) = texts
            .iter()
            .find(|(t, _)| t == "@")
            .expect("composer input text");
        let (_, andaman_pos) = texts
            .iter()
            .find(|(t, _)| t.contains("@Andaman"))
            .expect("mention popup row");
        let popup_rect = popup_rects
            .iter()
            .copied()
            .max_by(|a, b| {
                (a.width() * a.height())
                    .partial_cmp(&(b.width() * b.height()))
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .expect("popup frame rect");
        eprintln!(
            "composer input pos={comp_pos:?} @Andaman pos={andaman_pos:?} popup_rect={popup_rect:?}"
        );
        assert!(
            popup_rect.height() > 180.0,
            "popup should grow to the full 6-row height, got {popup_rect:?}"
        );
        assert!(
            comp_pos.y - popup_rect.bottom() < 40.0,
            "popup bottom should sit directly above the composer, popup={popup_rect:?} composer_y={}",
            comp_pos.y
        );
    }

    #[test]
    fn mention_insert_and_extract_uses_utf16_offsets() {
        let group = chat("c_group", "Group", ChatType::Group);
        let messages = vec![
            msg("1", "u_alice", Some("Alice")),
            msg("2", "u_bob", Some("สมชาย")),
        ];
        let candidates = collect_mention_candidates(&group, &messages, Some("u_me"));
        let alice = candidates
            .iter()
            .find(|c| c.display == "@Alice")
            .expect("alice candidate");
        assert!(alice.mid.as_deref() == Some("u_alice"));

        let mut draft = "hi @Al".to_string();
        let am = active_mention_query(&draft, draft.chars().count()).expect("query");
        let new_cursor =
            apply_mention_to_draft(&mut draft, am.at_char, am.cursor_char, &alice.display);
        assert_eq!(draft, "hi @Alice ");
        assert_eq!(new_cursor, draft.chars().count());

        // Thai text before the mention still resolves to the right UTF-16 span.
        let text = "สวัสดี @Alice และ @All";
        let spans = extract_text_mentions(text, &candidates);
        assert_eq!(spans.len(), 2);
        let utf16_before = "สวัสดี ".encode_utf16().count();
        assert_eq!(spans[0].start_utf16, utf16_before);
        assert_eq!(spans[0].end_utf16, utf16_before + "@Alice".len());
        assert_eq!(spans[0].mid.as_deref(), Some("u_alice"));
        assert_eq!(spans[1].mid, None);
    }
}
