use egui::{
    vec2, Align, Align2, Area, Color32, Context, CornerRadius, CursorIcon, Frame, Id, Key, Label,
    Layout, Margin, Modifiers, Order, Rect, RichText, ScrollArea, Sense, Stroke, TextEdit, Window,
};

use crate::domain::{ChatSummary, ChatType, UiCommand};
use crate::ui::icons::{self, IconKind};
use crate::ui::theme::LinePalette;

const MAX_QUICK_SWITCHER_RESULTS: usize = 12;

/// State for the `Ctrl+K` Quick Switcher command palette modal.
#[derive(Default)]
pub struct QuickSwitcherState {
    pub open: bool,
    pub query: String,
    pub selected_idx: usize,
    pub focus_requested: bool,
}

impl QuickSwitcherState {
    pub fn open(&mut self) {
        self.open = true;
        self.query.clear();
        self.selected_idx = 0;
        self.focus_requested = true;
    }

    pub fn close(&mut self) {
        self.open = false;
        self.query.clear();
        self.selected_idx = 0;
        self.focus_requested = false;
    }
}

/// Filter all chats (including empty ones) by case-insensitive substring on name or preview,
/// capped at 12 results.
pub fn filter_quick_switcher_chats<'a>(
    chats: &'a [ChatSummary],
    query: &str,
) -> Vec<&'a ChatSummary> {
    let needle = query.trim().to_lowercase();
    chats
        .iter()
        .filter(|chat| {
            if needle.is_empty() {
                true
            } else {
                chat.name.to_lowercase().contains(&needle)
                    || chat.last_message_preview.to_lowercase().contains(&needle)
            }
        })
        .take(MAX_QUICK_SWITCHER_RESULTS)
        .collect()
}

/// Move `selected_idx` by `delta` with safe wrap-around when `len > 0`.
pub fn move_selection(selected_idx: &mut usize, len: usize, delta: isize) {
    if len == 0 {
        *selected_idx = 0;
        return;
    }
    let len_isize = len as isize;
    let current = (*selected_idx % len) as isize;
    *selected_idx = (current + delta).rem_euclid(len_isize) as usize;
}

/// Render the centered `Ctrl+K` Quick Switcher modal with dim backdrop and keyboard navigation.
pub fn render_quick_switcher(
    ctx: &Context,
    state: &mut QuickSwitcherState,
    chats: &[ChatSummary],
    palette: &LinePalette,
    on_cmd: &mut dyn FnMut(UiCommand),
) {
    if !state.open {
        return;
    }

    if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
        state.close();
        return;
    }

    let initial_matches = filter_quick_switcher_chats(chats, &state.query);
    if initial_matches.is_empty() {
        state.selected_idx = 0;
    } else if state.selected_idx >= initial_matches.len() {
        state.selected_idx = initial_matches.len() - 1;
    }

    let (move_down, move_up, confirm_enter) = ctx.input_mut(|i| {
        (
            i.consume_key(Modifiers::NONE, Key::ArrowDown),
            i.consume_key(Modifiers::NONE, Key::ArrowUp),
            i.consume_key(Modifiers::NONE, Key::Enter),
        )
    });

    if move_down {
        move_selection(&mut state.selected_idx, initial_matches.len(), 1);
    } else if move_up {
        move_selection(&mut state.selected_idx, initial_matches.len(), -1);
    } else if confirm_enter {
        if let Some(chosen) = initial_matches.get(state.selected_idx) {
            on_cmd(UiCommand::SelectChat {
                chat_mid: chosen.chat_mid.clone(),
            });
            state.close();
            return;
        }
    }

    // Dim backdrop; clicking outside closes the quick switcher.
    let screen_rect = ctx.screen_rect();
    let mut close_requested = false;
    Area::new(Id::new("quick_switcher_backdrop"))
        .fixed_pos(screen_rect.min)
        .order(Order::Middle)
        .show(ctx, |ui| {
            let (rect, resp) = ui.allocate_exact_size(screen_rect.size(), Sense::click());
            ui.painter()
                .rect_filled(rect, CornerRadius::ZERO, Color32::from_black_alpha(110));
            if resp.clicked() {
                close_requested = true;
            }
        });

    let mut chosen_mid: Option<String> = None;

    Window::new("quick_switcher")
        .title_bar(false)
        .collapsible(false)
        .resizable(false)
        .order(Order::Foreground)
        .anchor(Align2::CENTER_TOP, [0.0, 84.0])
        .default_width(480.0)
        .min_width(480.0)
        .max_width(480.0)
        .frame(
            Frame::new()
                .fill(palette.card_bg)
                .stroke(Stroke::new(1.0_f32, palette.border))
                .corner_radius(CornerRadius::same(12))
                .inner_margin(Margin::same(14)),
        )
        .show(ctx, |ui| {
            let input_id = Id::new("quick_switcher_input");
            let is_focused = ui.memory(|m| m.has_focus(input_id));
            let capsule_w = ui.available_width();
            let mut input_changed = false;

            Frame::new()
                .fill(palette.surface_subtle)
                .corner_radius(CornerRadius::same(12))
                .stroke(if is_focused {
                    Stroke::new(1.5_f32, palette.accent)
                } else {
                    Stroke::new(1.0_f32, palette.border)
                })
                .inner_margin(Margin::symmetric(10, 0))
                .show(ui, |ui| {
                    ui.set_width((capsule_w - 20.0).max(160.0));
                    ui.set_height(38.0);
                    ui.horizontal_centered(|ui| {
                        ui.set_height(38.0);
                        ui.spacing_mut().item_spacing.x = 8.0;
                        let (icon_rect, _) =
                            ui.allocate_exact_size(vec2(16.0, 16.0), Sense::hover());
                        icons::paint_icon(
                            ui.painter(),
                            icon_rect,
                            IconKind::Search,
                            if is_focused {
                                palette.accent
                            } else {
                                palette.muted_text
                            },
                            1.6,
                        );

                        let input_w = (ui.available_width() - 4.0).max(100.0);
                        let input_resp = ui.add(
                            TextEdit::singleline(&mut state.query)
                                .id(input_id)
                                .frame(false)
                                .desired_width(input_w)
                                .hint_text("ค้นหาห้องแชทเพื่อสลับทันที..."),
                        );

                        if state.focus_requested {
                            input_resp.request_focus();
                            state.focus_requested = false;
                        }
                        if input_resp.changed() {
                            input_changed = true;
                        }
                    });
                });

            if input_changed {
                state.selected_idx = 0;
            }

            ui.add_space(10.0);

            let matches = filter_quick_switcher_chats(chats, &state.query);
            if matches.is_empty() {
                state.selected_idx = 0;
                ui.add_space(14.0);
                ui.vertical_centered(|ui| {
                    ui.label(
                        RichText::new("ไม่พบห้องแชทที่ตรงกับคำค้นหา")
                            .color(palette.muted_text),
                    );
                });
                ui.add_space(14.0);
            } else {
                if state.selected_idx >= matches.len() {
                    state.selected_idx = matches.len() - 1;
                }

                ScrollArea::vertical()
                    .id_salt("quick_switcher_list")
                    .max_height(330.0)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        for (idx, chat) in matches.iter().enumerate() {
                            let is_active = idx == state.selected_idx;
                            let avail_w = ui.available_width();
                            let (rect, resp) =
                                ui.allocate_exact_size(vec2(avail_w, 50.0), Sense::click());
                            let resp = resp.on_hover_cursor(CursorIcon::PointingHand);

                            if resp.hovered() {
                                state.selected_idx = idx;
                            }

                            let bg = if is_active {
                                palette.selected_chat_bg
                            } else if resp.hovered() {
                                palette.hover_chat_bg
                            } else {
                                Color32::TRANSPARENT
                            };

                            if bg != Color32::TRANSPARENT {
                                ui.painter().rect_filled(rect, CornerRadius::same(8), bg);
                            }

                            if is_active {
                                let bar_rect = Rect::from_min_size(
                                    rect.min + vec2(2.0, 8.0),
                                    vec2(3.0, rect.height() - 16.0),
                                );
                                ui.painter().rect_filled(
                                    bar_rect,
                                    CornerRadius::same(2),
                                    palette.accent,
                                );
                            }

                            let content_rect = rect.shrink2(vec2(10.0, 6.0));
                            let mut row_ui = ui.new_child(
                                egui::UiBuilder::new()
                                    .max_rect(content_rect)
                                    .layout(Layout::left_to_right(Align::Center)),
                            );

                            // Avatar (32x32)
                            icons::render_avatar(
                                &mut row_ui,
                                chat.avatar_local_path.as_deref(),
                                &chat.chat_mid,
                                &chat.name,
                                32.0,
                            );

                            row_ui.add_space(8.0);

                            row_ui.vertical(|ui| {
                                ui.set_width(ui.available_width());
                                ui.horizontal(|ui| {
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        if chat.unread_count > 0 {
                                            let count_text = if chat.unread_count > 99 {
                                                "99+".to_string()
                                            } else {
                                                chat.unread_count.to_string()
                                            };
                                            Frame::new()
                                                .fill(palette.unread_badge_bg)
                                                .corner_radius(CornerRadius::same(10))
                                                .inner_margin(Margin::symmetric(6, 1))
                                                .show(ui, |ui| {
                                                    ui.label(
                                                        RichText::new(count_text)
                                                            .size(10.0)
                                                            .strong()
                                                            .color(palette.unread_badge_text),
                                                    );
                                                });
                                        }

                                        let type_tag = match chat.chat_type {
                                            ChatType::Group => Some("Group"),
                                            ChatType::Room => Some("Room"),
                                            ChatType::User => None,
                                        };
                                        if let Some(tag) = type_tag {
                                            Frame::new()
                                                .fill(palette.surface_subtle)
                                                .corner_radius(CornerRadius::same(6))
                                                .inner_margin(Margin::symmetric(6, 1))
                                                .show(ui, |ui| {
                                                    ui.label(
                                                        RichText::new(tag)
                                                            .size(10.0)
                                                            .color(palette.muted_text),
                                                    );
                                                });
                                        }

                                        ui.with_layout(
                                            Layout::left_to_right(Align::Center),
                                            |ui| {
                                                ui.add(
                                                    Label::new(
                                                        RichText::new(&chat.name)
                                                            .strong()
                                                            .color(palette.primary_text),
                                                    )
                                                    .truncate(),
                                                );
                                            },
                                        );
                                    });
                                });

                                if !chat.last_message_preview.is_empty() {
                                    ui.add(
                                        Label::new(
                                            RichText::new(&chat.last_message_preview)
                                                .small()
                                                .color(palette.muted_text),
                                        )
                                        .truncate(),
                                    );
                                }
                            });

                            if resp.clicked() {
                                chosen_mid = Some(chat.chat_mid.clone());
                            }
                        }
                    });
            }

            ui.add_space(8.0);
            ui.separator();
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("↑↓ เลือกห้อง  •  Enter เปิดแชท  •  Esc ปิด")
                        .small()
                        .color(palette.muted_text),
                );
            });
        });

    if let Some(chat_mid) = chosen_mid {
        on_cmd(UiCommand::SelectChat { chat_mid });
        state.close();
    } else if close_requested {
        state.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_chat(mid: &str, name: &str, preview: &str, last_message_at: i64) -> ChatSummary {
        ChatSummary {
            chat_mid: mid.to_string(),
            name: name.to_string(),
            chat_type: ChatType::User,
            avatar_url: None,
            avatar_local_path: None,
            last_message_preview: preview.to_string(),
            last_message_at,
            unread_count: 0,
            is_e2ee_enabled: true,
        }
    }

    #[test]
    fn quick_switcher_filters_and_cycles_selection() {
        let mut chats = Vec::new();
        for idx in 0..15 {
            chats.push(sample_chat(
                &format!("u_{idx}"),
                &format!("Friend {idx}"),
                if idx == 14 { "secret keyword" } else { "" },
                0, // empty chats must still be searchable in quick switcher
            ));
        }

        // Empty query returns capped 12 results
        let all = filter_quick_switcher_chats(&chats, "");
        assert_eq!(all.len(), 12);

        // Matches by preview even when last_message_at == 0
        let by_preview = filter_quick_switcher_chats(&chats, "KEYWORD");
        assert_eq!(by_preview.len(), 1);
        assert_eq!(by_preview[0].chat_mid, "u_14");

        // Matches by name case-insensitively
        let by_name = filter_quick_switcher_chats(&chats, "friend 1");
        assert!(by_name.iter().any(|c| c.chat_mid == "u_1"));
        assert!(by_name.iter().any(|c| c.chat_mid == "u_10"));

        // Cycling selection wraps safely in both directions and handles empty lists
        let mut idx = 0usize;
        move_selection(&mut idx, 3, -1);
        assert_eq!(idx, 2);
        move_selection(&mut idx, 3, 1);
        assert_eq!(idx, 0);
        move_selection(&mut idx, 3, 1);
        assert_eq!(idx, 1);
        move_selection(&mut idx, 0, 1);
        assert_eq!(idx, 0);
    }
}
