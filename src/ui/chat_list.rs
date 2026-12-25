use egui::{
    pos2, vec2, Align, Align2, CollapsingHeader, Color32, CornerRadius, CursorIcon, FontId, Frame,
    Id, Label, Layout, Margin, PopupCloseBehavior, Rect, RichText, ScrollArea, Sense, Stroke,
    StrokeKind, TextEdit, Ui,
};

use crate::domain::{ChatSummary, ChatType, SearchHit, UiCommand};
use crate::ui::icons::{self, IconKind};
use crate::ui::quick_switcher::QuickSwitcherState;
use crate::ui::tab_bar::TabManager;
use crate::ui::theme::{ChatDensity, LinePalette};
use crate::ui::format_timestamp_short_with_today;

/// Smart filter tabs displayed at the top of the sidebar chat list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ChatFilterTab {
    #[default]
    All,
    Unread,
    Direct,
    Groups,
}

fn is_empty_chat(chat: &ChatSummary) -> bool {
    chat.last_message_at == 0 && chat.unread_count == 0 && chat.last_message_preview.is_empty()
}

/// Filter chats according to active tab, `hide_empty_chats`, and live search query.
///
/// When `query` is non-empty, search scans across all chats (bypassing `hide_empty_chats` and
/// `tab`) so users can always find friends they have not messaged yet.
pub fn filter_chats<'a>(
    chats: &'a [ChatSummary],
    tab: ChatFilterTab,
    hide_empty_chats: bool,
    query: &str,
) -> Vec<&'a ChatSummary> {
    let needle = query.trim().to_lowercase();
    if !needle.is_empty() {
        return chats
            .iter()
            .filter(|chat| {
                chat.name.to_lowercase().contains(&needle)
                    || chat.last_message_preview.to_lowercase().contains(&needle)
            })
            .collect();
    }

    chats
        .iter()
        .filter(|chat| {
            if hide_empty_chats && is_empty_chat(chat) {
                return false;
            }
            match tab {
                ChatFilterTab::All => true,
                ChatFilterTab::Unread => chat.unread_count > 0,
                ChatFilterTab::Direct => chat.chat_type == ChatType::User,
                ChatFilterTab::Groups => matches!(chat.chat_type, ChatType::Group | ChatType::Room),
            }
        })
        .collect()
}

/// Deterministic pastel/accent color for monogram avatars when no image is cached yet.
pub(crate) fn avatar_color(mid: &str) -> Color32 {
    const COLORS: &[Color32] = &[
        Color32::from_rgb(0x25, 0x63, 0xEB),
        Color32::from_rgb(0x05, 0x96, 0x69),
        Color32::from_rgb(0x7C, 0x3A, 0xED),
        Color32::from_rgb(0xD9, 0x77, 0x06),
        Color32::from_rgb(0x08, 0x91, 0xB2),
        Color32::from_rgb(0xDB, 0x27, 0x77),
    ];
    let hash = mid
        .bytes()
        .fold(0usize, |acc, b| acc.wrapping_mul(31).wrapping_add(usize::from(b)));
    COLORS[hash % COLORS.len()]
}

pub(crate) fn initial_char(name: &str) -> String {
    name.trim()
        .chars()
        .next()
        .map(|c| c.to_uppercase().to_string())
        .unwrap_or_else(|| "?".to_string())
}

/// Render the left-hand chat list sidebar, modern header, capsule search box, segmented filter
/// pills, SQLite FTS5 search hits, and density-aware chat rows.
#[allow(clippy::too_many_arguments)]
pub(super) fn render_chat_list(
    ui: &mut Ui,
    is_mock: bool,
    chat_density: ChatDensity,
    active_tab: &mut ChatFilterTab,
    hide_empty_chats: &mut bool,
    nav_rail_collapsed: &mut bool,
    quick_switcher: &mut QuickSwitcherState,
    focus_search_requested: &mut bool,
    palette: &LinePalette,
    chats: &[ChatSummary],
    drafts: &std::collections::HashMap<String, String>,
    outbox: &std::collections::BTreeMap<i64, crate::domain::PendingText>,
    organizer: &mut super::organizer::Organizer,
    manager: &mut super::management::Manager,
    automation: &mut super::automation::AutomationUi,
    tab_manager: &TabManager,
    search_query: &mut String,
    last_searched_query: &mut String,
    search_results: &mut Vec<SearchHit>,
    on_open_settings: &mut dyn FnMut(),
    on_cmd: &mut dyn FnMut(UiCommand),
) {
    // 1. Clean 56px balanced header bar
    Frame::new()
        .fill(palette.sidebar_bg)
        .inner_margin(Margin::symmetric(14, 0))
        .show(ui, |ui| {
            ui.set_height(56.0);
            ui.horizontal_centered(|ui| {
                ui.set_height(56.0);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;

                    let menu_popup_id = ui.make_persistent_id("chat_list_more_menu_popup");
                    let menu_open = ui.memory(|m| m.is_popup_open(menu_popup_id));
                    let more_resp = icons::icon_button(
                        ui,
                        IconKind::MoreHorizontal,
                        32.0,
                        16.0,
                        "ตัวเลือกเพิ่มเติม",
                        menu_open,
                        palette,
                    );
                    if more_resp.clicked() {
                        ui.memory_mut(|m| m.toggle_popup(menu_popup_id));
                    }

                    egui::popup::popup_below_widget(
                        ui,
                        menu_popup_id,
                        &more_resp,
                        PopupCloseBehavior::CloseOnClickOutside,
                        |ui| {
                            ui.set_min_width(220.0);
                            ui.spacing_mut().item_spacing.y = 4.0;

                            if ui.button("งานอัตโนมัติ · Ctrl+Shift+A").clicked() {
                                automation.show(tab_manager.active_chat_mid());
                                ui.memory_mut(|m| m.close_popup());
                            }
                            if ui.button("ค้นหาขั้นสูง · Ctrl+Shift+F").clicked() {
                                manager.browser.start(None, false, on_cmd);
                                ui.memory_mut(|m| m.close_popup());
                            }
                            if ui.button("แกลเลอรีทุกห้อง").clicked() {
                                manager.browser.start(None, true, on_cmd);
                                ui.memory_mut(|m| m.close_popup());
                            }
                            if ui.button("ดาวน์โหลด · Ctrl+D").clicked() {
                                manager.downloads_open = true;
                                ui.memory_mut(|m| m.close_popup());
                            }
                            ui.separator();
                            ui.checkbox(hide_empty_chats, "ซ่อนเพื่อนที่ยังไม่เคยคุย");

                            let nav_label = if *nav_rail_collapsed {
                                "แสดงแถบด้านซ้าย"
                            } else {
                                "ซ่อนแถบด้านซ้าย"
                            };
                            if ui
                                .add_sized(
                                    [ui.available_width(), 28.0],
                                    egui::Button::new(
                                        RichText::new(nav_label).color(palette.primary_text),
                                    )
                                    .fill(Color32::TRANSPARENT)
                                    .stroke(Stroke::NONE),
                                )
                                .clicked()
                            {
                                *nav_rail_collapsed = !*nav_rail_collapsed;
                                ui.memory_mut(|m| m.close_popup());
                            }

                            if ui
                                .add_sized(
                                    [ui.available_width(), 28.0],
                                    egui::Button::new(
                                        RichText::new("ตั้งค่า...").color(palette.primary_text),
                                    )
                                    .fill(Color32::TRANSPARENT)
                                    .stroke(Stroke::NONE),
                                )
                                .clicked()
                            {
                                on_open_settings();
                                ui.memory_mut(|m| m.close_popup());
                            }

                            ui.separator();

                            let confirm_logout_id =
                                ui.make_persistent_id("chat_list_confirm_logout");
                            let confirming_logout: bool = ui
                                .ctx()
                                .data(|d| d.get_temp(confirm_logout_id))
                                .unwrap_or(false);
                            if !confirming_logout {
                                if ui
                                    .add_sized(
                                        [ui.available_width(), 28.0],
                                        egui::Button::new(
                                            RichText::new("ออกจากระบบ").color(palette.error_text),
                                        )
                                        .fill(Color32::TRANSPARENT)
                                        .stroke(Stroke::NONE),
                                    )
                                    .clicked()
                                {
                                    ui.ctx()
                                        .data_mut(|d| d.insert_temp(confirm_logout_id, true));
                                }
                            } else {
                                ui.label(
                                    RichText::new("ยืนยันการออกจากระบบ?")
                                        .small()
                                        .strong()
                                        .color(palette.error_text),
                                );
                                ui.horizontal(|ui| {
                                    if ui
                                        .add(
                                            egui::Button::new(
                                                RichText::new("ยืนยัน").color(Color32::WHITE),
                                            )
                                            .fill(palette.notification),
                                        )
                                        .clicked()
                                    {
                                        ui.ctx()
                                            .data_mut(|d| d.remove_temp::<bool>(confirm_logout_id));
                                        on_cmd(UiCommand::Logout);
                                        ui.memory_mut(|m| m.close_popup());
                                    }
                                    if ui.button("ยกเลิก").clicked() {
                                        ui.ctx()
                                            .data_mut(|d| d.remove_temp::<bool>(confirm_logout_id));
                                    }
                                });
                            }
                        },
                    );
                    if !menu_open {
                        let confirm_logout_id =
                            ui.make_persistent_id("chat_list_confirm_logout");
                        ui.ctx()
                            .data_mut(|d| d.remove_temp::<bool>(confirm_logout_id));
                    }

                    if icons::icon_button(
                        ui,
                        IconKind::Refresh,
                        32.0,
                        16.0,
                        "รีเฟรชรายชื่อแชท",
                        false,
                        palette,
                    )
                    .clicked()
                    {
                        on_cmd(UiCommand::RefreshChats);
                    }

                    if icons::icon_button(
                        ui,
                        IconKind::Plus,
                        32.0,
                        16.0,
                        "เปิดแชท / สร้างการสนทนาใหม่ (Ctrl+K)",
                        false,
                        palette,
                    )
                    .clicked()
                    {
                        quick_switcher.open();
                    }

                    ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                        ui.label(
                            RichText::new("แชท")
                                .size(19.0)
                                .strong()
                                .color(palette.primary_text),
                        );
                        if is_mock {
                            Frame::new()
                                .fill(palette.warning_bg)
                                .corner_radius(CornerRadius::same(6))
                                .inner_margin(Margin::symmetric(6, 2))
                                .show(ui, |ui| {
                                    ui.label(
                                        RichText::new("[MOCK]")
                                            .size(10.0)
                                            .strong()
                                            .color(palette.warning_text),
                                    );
                                });
                        }
                    });
                });
            });
        });

    // 2. Modern 40px rounded capsule search box
    let search_id = Id::new("sidebar_search_input");
    let is_search_focused = ui.memory(|m| m.has_focus(search_id));
    let search_stroke = if is_search_focused {
        Stroke::new(1.5_f32, palette.accent)
    } else {
        Stroke::new(1.0_f32, palette.border)
    };

    Frame::new()
        .inner_margin(Margin::symmetric(12, 0))
        .show(ui, |ui| {
            Frame::new()
                .fill(palette.surface_bg)
                .corner_radius(CornerRadius::same(12))
                .stroke(search_stroke)
                .inner_margin(Margin::symmetric(10, 0))
                .show(ui, |ui| {
                    ui.set_height(40.0);
                    ui.horizontal_centered(|ui| {
                        ui.set_height(40.0);
                        ui.spacing_mut().item_spacing.x = 8.0;

                        let (icon_rect, _) =
                            ui.allocate_exact_size(vec2(16.0, 16.0), Sense::hover());
                        icons::paint_icon(
                            ui.painter(),
                            icon_rect,
                            IconKind::Search,
                            if is_search_focused {
                                palette.accent
                            } else {
                                palette.muted_text
                            },
                            1.6,
                        );

                        let has_text = !search_query.is_empty();
                        let clear_reserve = if has_text { 32.0 } else { 4.0 };
                        let input_w = (ui.available_width() - clear_reserve).max(60.0);

                        let resp = ui.add(
                            TextEdit::singleline(search_query)
                                .id(search_id)
                                .frame(false)
                                .desired_width(input_w)
                                .hint_text("ค้นหาแชทหรือข้อความ"),
                        );

                        if *focus_search_requested {
                            resp.request_focus();
                            *focus_search_requested = false;
                        }

                        if has_text
                            && icons::icon_button(
                                ui,
                                IconKind::Close,
                                24.0,
                                12.0,
                                "ล้างคำค้นหา",
                                false,
                                palette,
                            )
                            .clicked()
                        {
                            search_query.clear();
                            last_searched_query.clear();
                            search_results.clear();
                        }
                    });
                });
        });

    let trimmed = search_query.trim().to_string();
    if !trimmed.is_empty() && trimmed != *last_searched_query {
        *last_searched_query = trimmed.clone();
        on_cmd(UiCommand::SearchLocal {
            query: trimmed.clone(),
        });
    } else if trimmed.is_empty() && (!last_searched_query.is_empty() || !search_results.is_empty())
    {
        last_searched_query.clear();
        search_results.clear();
    }

    ui.add_space(10.0);

    // 3. Modern Segmented Control Filter Tabs
    let total_unread: u32 = chats.iter().map(|c| c.unread_count).sum();
    render_segmented_filter_tabs(ui, active_tab, total_unread, palette);
    organizer.sidebar(ui);

    ui.add_space(8.0);

    // Subtle hairline divider
    let sep_rect = ui.allocate_space(vec2(ui.available_width(), 1.0)).1;
    ui.painter().hline(
        sep_rect.x_range(),
        sep_rect.center().y,
        Stroke::new(1.0_f32, palette.border),
    );

    // 4. Scrollable content: optional SQLite FTS5 search hits + filtered chat rows
    let selected_chat_mid = tab_manager.active_chat_mid();
    let today = chrono::Local::now().date_naive();
    ScrollArea::vertical()
        .id_salt("chat_list_scroll")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.add_space(4.0);

            let search_results: Vec<_> = search_results
                .iter()
                .filter(|hit| organizer.includes(&hit.chat_mid))
                .collect();
            if !trimmed.is_empty() && !search_results.is_empty() {
                Frame::new()
                    .fill(palette.card_bg)
                    .inner_margin(Margin::symmetric(10, 6))
                    .show(ui, |ui| {
                        CollapsingHeader::new(
                            RichText::new(format!(
                                "ผลการค้นหาข้อความ (SQLite) ({})",
                                search_results.len()
                            ))
                            .small()
                            .strong()
                            .color(palette.accent),
                        )
                        .default_open(true)
                        .show(ui, |ui| {
                            for hit in search_results {
                                let row_resp = Frame::new()
                                    .fill(palette.surface_subtle)
                                    .corner_radius(CornerRadius::same(10))
                                    .inner_margin(Margin::symmetric(10, 6))
                                    .show(ui, |ui| {
                                        ui.horizontal(|ui| {
                                            ui.add(
                                                Label::new(
                                                    RichText::new(&hit.chat_name)
                                                        .small()
                                                        .strong()
                                                        .color(palette.primary_text),
                                                )
                                                .truncate(),
                                            );
                                            ui.with_layout(
                                                Layout::right_to_left(Align::Center),
                                                |ui| {
                                                    ui.label(
                                                        RichText::new(
                                                            format_timestamp_short_with_today(
                                                                hit.created_at,
                                                                today,
                                                            ),
                                                        )
                                                        .size(10.5)
                                                        .color(palette.muted_text),
                                                    );
                                                },
                                            );
                                        });
                                        ui.add(
                                            Label::new(
                                                RichText::new(&hit.snippet)
                                                    .small()
                                                    .color(palette.muted_text),
                                            )
                                            .truncate(),
                                        );
                                    })
                                    .response
                                    .interact(Sense::click())
                                    .on_hover_cursor(CursorIcon::PointingHand);

                                if row_resp.clicked() {
                                    on_cmd(UiCommand::JumpToMessage {
                                        message_id: hit.message_id.clone(),
                                        chat_mid: hit.chat_mid.clone(),
                                    });
                                }
                                ui.add_space(4.0);
                            }
                        });
                    });
                ui.separator();
            }

            let mut previews: std::collections::HashMap<&String, (String, bool)> =
                std::collections::HashMap::new();
            for (mid, text) in drafts {
                if !text.is_empty() {
                    previews.insert(
                        mid,
                        (
                            format!("ร่าง · {}", text.chars().take(80).collect::<String>()),
                            false,
                        ),
                    );
                }
            }
            for item in outbox.values().filter(|item| !item.sending) {
                previews.insert(&item.chat_mid, ("รอตรวจสอบการส่ง".to_owned(), true));
            }
            let filtered = filter_chats(chats, *active_tab, false, &trimmed);
            let filtered: Vec<_> = filtered
                .into_iter()
                .filter(|chat| organizer.includes(&chat.chat_mid))
                .filter(|chat| {
                    !*hide_empty_chats
                        || !trimmed.is_empty()
                        || !is_empty_chat(chat)
                        || previews.contains_key(&chat.chat_mid)
                })
                .collect();

            if filtered.is_empty() {
                ui.add_space(28.0);
                ui.vertical_centered(|ui| {
                    let msg = if organizer.folder.is_some() {
                        "ไม่มีห้องที่ตรงกับตัวกรองในโฟลเดอร์นี้"
                    } else if trimmed.is_empty()
                        && *active_tab == ChatFilterTab::All
                        && *hide_empty_chats
                        && !chats.is_empty()
                    {
                        "ยังไม่มีแชทที่คุยล่าสุด (ปิดตัวกรองได้ในเมนู ⋯)"
                    } else {
                        "ไม่พบห้องแชท"
                    };
                    ui.label(RichText::new(msg).small().color(palette.muted_text));
                });
                return;
            }

            for chat in filtered {
                let is_selected = selected_chat_mid == Some(chat.chat_mid.as_str());
                let is_pinned = tab_manager.is_pinned(&chat.chat_mid);
                let local_preview = previews
                    .get(&chat.chat_mid)
                    .map(|(text, is_error)| (text.as_str(), *is_error));
                render_chat_row(
                    ui,
                    chat,
                    local_preview,
                    organizer,
                    chat_density,
                    is_selected,
                    is_pinned,
                    today,
                    palette,
                    on_cmd,
                );
            }
            ui.add_space(6.0);
        });
}

fn render_segmented_filter_tabs(
    ui: &mut Ui,
    active_tab: &mut ChatFilterTab,
    total_unread: u32,
    palette: &LinePalette,
) {
    Frame::new()
        .inner_margin(Margin::symmetric(12, 0))
        .show(ui, |ui| {
            let track_fill = palette.surface_subtle;
            let active_fill = if palette.surface_bg == palette.surface_subtle {
                palette.selected_chat_bg
            } else {
                palette.surface_bg
            };

            Frame::new()
                .fill(track_fill)
                .corner_radius(CornerRadius::same(10))
                .stroke(Stroke::new(1.0_f32, palette.border))
                .inner_margin(Margin::same(3))
                .show(ui, |ui| {
                    let gap = 2.0;
                    let total_w = (ui.available_width() - gap * 3.0).max(160.0);
                    let weights: [f32; 4] = if total_unread > 0 {
                        [0.21, 0.36, 0.23, 0.20]
                    } else {
                        [0.24, 0.28, 0.26, 0.22]
                    };
                    let tabs = [
                        (ChatFilterTab::All, "ทั้งหมด"),
                        (ChatFilterTab::Unread, "ยังไม่อ่าน"),
                        (ChatFilterTab::Direct, "ส่วนตัว"),
                        (ChatFilterTab::Groups, "กลุ่ม"),
                    ];

                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = gap;
                        for (idx, (tab, label)) in tabs.into_iter().enumerate() {
                            let is_active = *active_tab == tab;
                            let seg_w = (total_w * weights[idx]).max(38.0);
                            let (rect, mut resp) =
                                ui.allocate_exact_size(vec2(seg_w, 28.0), Sense::click());
                            resp = resp.on_hover_cursor(CursorIcon::PointingHand);

                            if is_active {
                                ui.painter().rect(
                                    rect,
                                    CornerRadius::same(7),
                                    active_fill,
                                    Stroke::new(1.0_f32, palette.border),
                                    StrokeKind::Inside,
                                );
                            } else if resp.hovered() {
                                ui.painter().rect_filled(
                                    rect,
                                    CornerRadius::same(7),
                                    palette.hover_chat_bg,
                                );
                            }

                            let text_color = if is_active {
                                palette.accent
                            } else if resp.hovered() {
                                palette.primary_text
                            } else {
                                palette.muted_text
                            };

                            let font = FontId::proportional(12.0);
                            if tab == ChatFilterTab::Unread && total_unread > 0 {
                                let badge_text = icons::format_unread_badge_label(total_unread);
                                let label_galley = ui.painter().layout_no_wrap(
                                    label.to_string(),
                                    font,
                                    text_color,
                                );
                                let badge_galley = ui.painter().layout_no_wrap(
                                    badge_text.clone(),
                                    FontId::proportional(9.5),
                                    palette.unread_badge_text,
                                );
                                let badge_h = 16.0;
                                let badge_w = icons::compute_unread_badge_width(
                                    &badge_text,
                                    badge_galley.size().x,
                                    badge_h,
                                );
                                let inner_gap = 4.0;
                                let combined_w = label_galley.size().x + inner_gap + badge_w;
                                let start_x = rect.center().x - combined_w * 0.5;

                                ui.painter().galley(
                                    pos2(start_x, rect.center().y - label_galley.size().y * 0.5),
                                    label_galley.clone(),
                                    text_color,
                                );

                                let badge_rect = Rect::from_min_size(
                                    pos2(
                                        start_x + label_galley.size().x + inner_gap,
                                        rect.center().y - badge_h * 0.5,
                                    ),
                                    vec2(badge_w, badge_h),
                                );
                                icons::paint_unread_badge_rect(
                                    ui.painter(),
                                    badge_rect,
                                    badge_galley,
                                    palette.unread_badge_bg,
                                    palette.unread_badge_text,
                                );
                            } else {
                                ui.painter().text(
                                    rect.center(),
                                    Align2::CENTER_CENTER,
                                    label,
                                    font,
                                    text_color,
                                );
                            }

                            if resp.clicked() {
                                *active_tab = tab;
                            }
                        }
                    });
                });
        });
}

fn lerp_alpha(color: Color32, factor: f32) -> Color32 {
    let a = ((color.a() as f32) * factor.clamp(0.0, 1.0)).round() as u8;
    Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), a)
}

#[allow(clippy::too_many_arguments)]
fn render_chat_row(
    ui: &mut Ui,
    chat: &ChatSummary,
    local_preview: Option<(&str, bool)>,
    organizer: &mut super::organizer::Organizer,
    density: ChatDensity,
    is_selected: bool,
    is_pinned: bool,
    today: chrono::NaiveDate,
    palette: &LinePalette,
    on_cmd: &mut dyn FnMut(UiCommand),
) {
    let (row_height, avatar_size) = match density {
        ChatDensity::Comfortable => (72.0, 44.0),
        ChatDensity::Compact => (60.0, 38.0),
    };
    let avail_w = ui.available_width();
    let (rect, resp) = ui.allocate_exact_size(vec2(avail_w, row_height), Sense::click());
    let resp = resp.on_hover_cursor(CursorIcon::PointingHand);

    let hover_t = ui.ctx().animate_bool_responsive(
        ui.id().with(("chat_row_hover", &chat.chat_mid)),
        resp.hovered(),
    );

    let pill_rect = rect.shrink2(vec2(8.0, 2.0));
    let bg = if is_selected {
        palette.selected_chat_bg
    } else if hover_t > 0.01 {
        lerp_alpha(palette.hover_chat_bg, hover_t)
    } else {
        Color32::TRANSPARENT
    };

    if bg != Color32::TRANSPARENT {
        ui.painter()
            .rect_filled(pill_rect, CornerRadius::same(12), bg);
    }

    if is_selected {
        let bar_inset = (pill_rect.height() * 0.20).clamp(8.0, 14.0);
        let indicator = Rect::from_min_size(
            pill_rect.min + vec2(3.0, bar_inset),
            vec2(3.0, (pill_rect.height() - bar_inset * 2.0).max(16.0)),
        );
        ui.painter()
            .rect_filled(indicator, CornerRadius::same(2), palette.accent);
    }

    let content_rect = pill_rect.shrink2(vec2(10.0, 6.0));
    let mut row_ui = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(content_rect)
            .layout(Layout::left_to_right(Align::Center)),
    );

    icons::render_avatar(
        &mut row_ui,
        chat.avatar_local_path.as_deref(),
        &chat.chat_mid,
        &chat.name,
        avatar_size,
    );

    row_ui.add_space(10.0);

    row_ui.vertical(|ui| {
        ui.set_width(ui.available_width());
        let v_pad = match density {
            ChatDensity::Comfortable => 4.0,
            ChatDensity::Compact => 1.0,
        };
        ui.add_space(v_pad);

        // Top row: Contact name + subtle pin/E2EE icons + right timestamp
        ui.horizontal(|ui| {
            let ts = format_timestamp_short_with_today(chat.last_message_at, today);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 5.0;
                if !ts.is_empty() {
                    ui.label(
                        RichText::new(ts)
                            .size(11.5)
                            .color(palette.muted_text),
                    );
                }

                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 5.0;
                    let show_pin = chat.is_favorite || is_pinned;
                    let badges_reserve = if show_pin { 16.0 } else { 0.0 }
                        + if chat.is_muted { 16.0 } else { 0.0 }
                        + if chat.is_e2ee_enabled { 16.0 } else { 0.0 };
                    let name_max_w = (ui.available_width() - badges_reserve).max(40.0);
                    ui.scope(|ui| {
                        ui.set_max_width(name_max_w);
                        ui.add(
                            Label::new(
                                RichText::new(&chat.name)
                                    .size(14.5)
                                    .strong()
                                    .color(palette.primary_text),
                            )
                            .truncate()
                            .selectable(false),
                        );
                    });

                    if show_pin {
                        let (pin_rect, _) =
                            ui.allocate_exact_size(vec2(11.0, 11.0), Sense::hover());
                        icons::paint_icon(
                            ui.painter(),
                            pin_rect,
                            IconKind::Pin,
                            palette.accent,
                            1.4,
                        );
                    }

                    if chat.is_muted {
                        let (mute_rect, _) =
                            ui.allocate_exact_size(vec2(11.0, 11.0), Sense::hover());
                        icons::paint_icon(
                            ui.painter(),
                            mute_rect,
                            IconKind::BellOff,
                            palette.muted_text,
                            1.4,
                        );
                    }

                    if chat.is_e2ee_enabled {
                        let (lock_rect, _) =
                            ui.allocate_exact_size(vec2(11.0, 11.0), Sense::hover());
                        icons::paint_icon(
                            ui.painter(),
                            lock_rect,
                            IconKind::Lock,
                            palette.e2ee_badge,
                            1.4,
                        );
                    }
                });
            });
        });

        ui.add_space(match density {
            ChatDensity::Comfortable => 4.0,
            ChatDensity::Compact => 2.0,
        });

        // Bottom row: Secondary preview + #EF4444 rounded unread count badge
        ui.horizontal(|ui| {
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if chat.unread_count > 0 {
                    icons::render_unread_badge(
                        ui,
                        chat.unread_count,
                        18.0,
                        10.5,
                        palette.unread_badge_bg,
                        palette.unread_badge_text,
                    );
                }

                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                    let (preview, preview_color) = if let Some((local, is_error)) = local_preview {
                        (
                            local,
                            if is_error {
                                palette.error_text
                            } else {
                                palette.accent
                            },
                        )
                    } else if chat.last_message_preview.is_empty() {
                        (" ", palette.muted_text)
                    } else {
                        (chat.last_message_preview.as_str(), palette.muted_text)
                    };
                    ui.add(
                        Label::new(RichText::new(preview).size(13.0).color(preview_color))
                            .truncate()
                            .selectable(false),
                    );
                });
            });
        });
    });

    if resp.clicked() {
        on_cmd(UiCommand::SelectChat {
            chat_mid: chat.chat_mid.clone(),
        });
    }

    resp.context_menu(|ui| {
        organizer.membership(ui, &chat.chat_mid);
        let fav_label = if chat.is_favorite {
            "เลิกปักหมุดแชท"
        } else {
            "ปักหมุดแชท"
        };
        if ui.button(fav_label).clicked() {
            on_cmd(UiCommand::SetChatFavorite {
                chat_mid: chat.chat_mid.clone(),
                favorite: !chat.is_favorite,
            });
            ui.close_menu();
        }

        let mute_label = if chat.is_muted {
            "เปิดเสียงแจ้งเตือน"
        } else {
            "ปิดเสียงแจ้งเตือน"
        };
        if ui.button(mute_label).clicked() {
            on_cmd(UiCommand::SetChatMuted {
                chat_mid: chat.chat_mid.clone(),
                muted: !chat.is_muted,
            });
            ui.close_menu();
        }

        if chat.unread_count > 0 && ui.button("ทำเครื่องหมายว่าอ่านแล้ว").clicked() {
            on_cmd(UiCommand::MarkChatRead {
                chat_mid: chat.chat_mid.clone(),
            });
            ui.close_menu();
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_chat(
        mid: &str,
        name: &str,
        chat_type: ChatType,
        preview: &str,
        last_message_at: i64,
        unread_count: u32,
    ) -> ChatSummary {
        ChatSummary {
            chat_mid: mid.to_string(),
            name: name.to_string(),
            chat_type,
            avatar_url: None,
            avatar_local_path: None,
            last_message_preview: preview.to_string(),
            last_message_at,
            unread_count,
            is_e2ee_enabled: true,
            is_muted: false,
            is_favorite: false,
        }
    }

    #[test]
    fn filter_chats_handles_tabs_hide_empty_and_search_bypass() {
        let chats = vec![
            mk_chat("u_active", "Mint", ChatType::User, "สวัสดี", 1_700_000_000_000, 2),
            mk_chat("u_empty", "Silent Friend", ChatType::User, "", 0, 0),
            mk_chat("g_team", "Rust Team", ChatType::Group, "deploy done", 1_700_000_005_000, 0),
            mk_chat("r_ops", "Ops Room", ChatType::Room, "alert", 1_700_000_009_000, 1),
        ];

        // Hide empty chats in All tab
        let visible_all = filter_chats(&chats, ChatFilterTab::All, true, "");
        assert_eq!(visible_all.len(), 3);
        assert!(!visible_all.iter().any(|c| c.chat_mid == "u_empty"));

        // Include empty chats when hide_empty_chats is false
        let visible_with_empty = filter_chats(&chats, ChatFilterTab::All, false, "");
        assert_eq!(visible_with_empty.len(), 4);

        // Unread tab
        let unread = filter_chats(&chats, ChatFilterTab::Unread, true, "");
        let unread_mids: Vec<&str> = unread.iter().map(|c| c.chat_mid.as_str()).collect();
        assert_eq!(unread_mids, vec!["u_active", "r_ops"]);

        // Direct tab (respects hide_empty_chats)
        let direct = filter_chats(&chats, ChatFilterTab::Direct, true, "");
        assert_eq!(direct.len(), 1);
        assert_eq!(direct[0].chat_mid, "u_active");

        // Groups tab includes both Group and Room
        let groups = filter_chats(&chats, ChatFilterTab::Groups, true, "");
        let group_mids: Vec<&str> = groups.iter().map(|c| c.chat_mid.as_str()).collect();
        assert_eq!(group_mids, vec!["g_team", "r_ops"]);

        // Search bypasses hide_empty_chats and tab filter so silent friends are always findable
        let searched = filter_chats(&chats, ChatFilterTab::Groups, true, "silent");
        assert_eq!(searched.len(), 1);
        assert_eq!(searched[0].chat_mid, "u_empty");
    }
}
