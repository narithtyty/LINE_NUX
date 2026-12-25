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

use crate::domain::{ChatMessage, ChatSummary, UiCommand};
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

#[allow(clippy::too_many_arguments)]
pub(super) fn render_composer_panel(
    ui: &mut Ui,
    chat: &ChatSummary,
    view_state: &mut ChatViewState,
    palette: &LinePalette,
    draft: &mut String,
    staged_attachment: &mut Option<StagedAttachment>,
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
                && staged_attachment.is_some()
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
                    let reply_to_message_id = view_state.reply_target_id.take();
                    on_cmd(UiCommand::SendText {
                        chat_mid: chat.chat_mid.clone(),
                        text,
                        reply_to_message_id,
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
    images_dir: &Path,
    staged_attachment: &mut Option<StagedAttachment>,
    palette: &LinePalette,
    on_cmd: &mut dyn FnMut(UiCommand),
) {
    let Some(staged) = staged_attachment.clone() else {
        return;
    };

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
            let file_name = staged_path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .and_then(|s| crate::media::display_file_name(&s))
                .unwrap_or_else(|| {
                    if is_image {
                        "image".to_string()
                    } else {
                        "file".to_string()
                    }
                });

            ui.horizontal(|ui| {
                if is_image {
                    ui.add(
                        Image::new(file_uri(&staged_path))
                            .fit_to_exact_size(vec2(52.0, 52.0))
                            .corner_radius(CornerRadius::same(8)),
                    );
                } else {
                    let ext_badge = crate::media::file_extension_badge(&file_name);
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

                let subtitle = if is_image {
                    "พร้อมส่งรูปภาพ — กด Enter หรือคลิก \"ส่งรูป\"".to_string()
                } else {
                    let ext_prefix = crate::media::file_extension(&file_name)
                        .map(|ext| format!("ไฟล์ {ext}  •  "))
                        .unwrap_or_default();
                    let size_prefix = std::fs::metadata(&staged_path)
                        .map(|m| format!("{}  •  ", format_file_size(m.len())))
                        .unwrap_or_default();
                    format!("{ext_prefix}{size_prefix}พร้อมส่งไฟล์ — กด Enter หรือคลิก \"ส่งไฟล์\"")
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
                                    RichText::new(&file_name)
                                        .strong()
                                        .color(palette.primary_text),
                                )
                                .truncate(),
                            )
                            .on_hover_text(&file_name);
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
                    chat_mid: chat_mid.to_string(),
                    file_path,
                });
            }
            StagedAttachment::File(file_path) => {
                on_cmd(UiCommand::SendFile {
                    chat_mid: chat_mid.to_string(),
                    file_path,
                });
            }
        }
    } else if cancel_staged {
        if let Some(old) = staged_attachment.take() {
            cleanup_ephemeral_staged_file(old.path(), images_dir);
        }
    }
}

pub(super) fn spawn_clipboard_image_paste(
    chat_mid: String,
    images_dir: PathBuf,
    tx: Sender<(String, StagedAttachment)>,
    ctx: Context,
) {
    std::thread::spawn(move || {
        let png_bytes =
            read_clipboard_command_stdout("wl-paste", &["--no-newline", "--type", "image/png"])
                .or_else(|| {
                    read_clipboard_command_stdout(
                        "xclip",
                        &["-selection", "clipboard", "-t", "image/png", "-o"],
                    )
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
}
