use std::path::PathBuf;

use egui::{
    vec2, Align, Button, Color32, CornerRadius, CursorIcon, Frame, Image, Label, Layout, Margin,
    RichText, ScrollArea, Sense, SidePanel, Stroke, Ui,
};

use crate::domain::{ChatMessage, ChatSummary, ChatType, MessageContent};
use crate::ui::icons::{self, IconKind};
use crate::ui::tab_bar::TabBarAction;
use crate::ui::theme::LinePalette;
use crate::ui::file_uri;

use super::{ChatViewAction, ImagePreviewState};

pub(super) fn render_info_panel(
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
                                RichText::new(format!(
                                    "ข้อความที่โหลดแล้ว: {} ข้อความ",
                                    messages.len()
                                ))
                                .small()
                                .color(palette.primary_text),
                            );
                        });

                    ui.add_space(14.0);

                    // Shared Images Grid (up to 12 most recent cached images)
                    let shared_images: Vec<&PathBuf> = messages
                        .iter()
                        .rev()
                        .filter(|m| !m.is_unsent)
                        .filter_map(|m| match &m.content {
                            MessageContent::Image {
                                local_path: Some(p),
                                ..
                            } if crate::media::is_non_empty_file(p) => Some(p),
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
                                    let thumb_size = vec2(68.0, 68.0);
                                    let candidate_rect =
                                        egui::Rect::from_min_size(ui.cursor().min, thumb_size);
                                    if !crate::ui::is_rect_near_viewport(
                                        candidate_rect,
                                        ui.clip_rect(),
                                        crate::ui::LAZY_IMAGE_PRELOAD_MARGIN_PX,
                                    ) {
                                        let (rect, _) =
                                            ui.allocate_exact_size(thumb_size, Sense::hover());
                                        ui.painter().rect_filled(
                                            rect,
                                            CornerRadius::same(8),
                                            palette.surface_subtle,
                                        );
                                    } else {
                                        let resp = ui
                                            .add(
                                                Image::new(file_uri(path))
                                                    .fit_to_exact_size(thumb_size)
                                                    .corner_radius(CornerRadius::same(8))
                                                    .sense(Sense::click()),
                                            )
                                            .on_hover_cursor(CursorIcon::PointingHand);
                                        if resp.clicked() {
                                            preview_image.open((*path).clone());
                                        }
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
