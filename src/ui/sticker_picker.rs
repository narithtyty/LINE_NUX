use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use egui::{
    vec2, Align, Align2, Button, CornerRadius, CursorIcon, FontId, Frame, Grid, Image, Layout,
    Margin, Rect, RichText, ScrollArea, Sense, Stroke, TopBottomPanel, Ui,
};

use crate::domain::{StickerPack, UiCommand};
use crate::ui::file_uri;
use crate::ui::theme::LinePalette;

fn truncate_pack_title(title: &str, max_chars: usize) -> String {
    let trimmed = title.trim();
    if trimmed.chars().count() <= max_chars {
        trimmed.to_string()
    } else {
        let prefix: String = trimmed.chars().take(max_chars.saturating_sub(1)).collect();
        format!("{prefix}…")
    }
}

/// Render the docked bottom sticker drawer inside the chat panel when `*open` is true.
#[allow(clippy::too_many_arguments)]
pub fn render_sticker_drawer(
    ui: &mut Ui,
    open: &mut bool,
    chat_mid: &str,
    packs: &[StickerPack],
    selected_pack_idx: &mut usize,
    sticker_paths: &HashMap<String, PathBuf>,
    prefetched: &mut HashSet<String>,
    palette: &LinePalette,
    on_cmd: &mut dyn FnMut(UiCommand),
) {
    if !*open || packs.is_empty() {
        return;
    }

    if *selected_pack_idx >= packs.len() {
        *selected_pack_idx = packs.len() - 1;
    }

    let active_pack = &packs[*selected_pack_idx];
    for sticker_id in &active_pack.sticker_ids {
        if !sticker_paths.contains_key(sticker_id) && prefetched.insert(sticker_id.clone()) {
            on_cmd(UiCommand::PrefetchSticker {
                sticker_id: sticker_id.clone(),
            });
        }
    }

    let mut close_drawer = false;
    let mut refresh_packs = false;
    let mut next_pack_idx: Option<usize> = None;
    let mut clicked_sticker: Option<(String, String, String, Option<String>)> = None;

    TopBottomPanel::bottom("sticker_drawer")
        .exact_height(235.0)
        .frame(
            Frame::new()
                .fill(palette.surface_bg)
                .stroke(Stroke::new(1.0_f32, palette.border))
                .inner_margin(Margin::symmetric(12, 8)),
        )
        .show_inside(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("สติกเกอร์")
                        .strong()
                        .color(palette.primary_text),
                );
                ui.label(
                    RichText::new("คลิกเพื่อส่ง")
                        .small()
                        .color(palette.muted_text),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui
                        .small_button(RichText::new("✕").color(palette.muted_text))
                        .on_hover_text("ปิด")
                        .clicked()
                    {
                        close_drawer = true;
                    }
                    if ui
                        .small_button(RichText::new("↻").color(palette.muted_text))
                        .on_hover_text("โหลดชุดสติกเกอร์ของฉันใหม่")
                        .clicked()
                    {
                        refresh_packs = true;
                    }
                });
            });

            ui.add_space(4.0);

            ScrollArea::horizontal()
                .id_salt("sticker_pack_tabs")
                .max_height(28.0)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        for (idx, pack) in packs.iter().enumerate() {
                            let selected = idx == *selected_pack_idx;
                            let short_title = truncate_pack_title(&pack.title, 18);
                            let pill = if selected {
                                Button::new(
                                    RichText::new(short_title)
                                        .small()
                                        .strong()
                                        .color(palette.on_accent),
                                )
                                .fill(palette.accent)
                                .stroke(Stroke::NONE)
                                .corner_radius(CornerRadius::same(12))
                            } else {
                                Button::new(
                                    RichText::new(short_title)
                                        .small()
                                        .color(palette.primary_text),
                                )
                                .fill(palette.surface_subtle)
                                .stroke(Stroke::new(1.0_f32, palette.border))
                                .corner_radius(CornerRadius::same(12))
                            };

                            let btn_resp = ui
                                .add(pill)
                                .on_hover_cursor(CursorIcon::PointingHand)
                                .on_hover_text(&pack.title);
                            if btn_resp.clicked() {
                                next_pack_idx = Some(idx);
                            }
                        }
                    });
                });

            ui.add_space(6.0);

            let cols = (ui.available_width() / 76.0).floor().max(4.0) as usize;

            ScrollArea::vertical()
                .id_salt(("sticker_drawer_scroll", &active_pack.package_id))
                .max_height(162.0)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    Grid::new(("sticker_drawer_grid", &active_pack.package_id))
                        .spacing([8.0, 8.0])
                        .show(ui, |ui| {
                            for (idx, sticker_id) in active_pack.sticker_ids.iter().enumerate() {
                                let (rect, resp) =
                                    ui.allocate_exact_size(vec2(68.0, 68.0), Sense::click());
                                let resp = resp.on_hover_cursor(CursorIcon::PointingHand);
                                let hovered = resp.hovered();
                                let bg = if hovered {
                                    palette.selected_chat_bg
                                } else {
                                    palette.surface_subtle
                                };
                                let border = if hovered {
                                    Stroke::new(1.5_f32, palette.accent)
                                } else {
                                    Stroke::new(1.0_f32, palette.border)
                                };

                                ui.painter().rect(
                                    rect,
                                    CornerRadius::same(10),
                                    bg,
                                    border,
                                    egui::StrokeKind::Inside,
                                );

                                let inner_rect = rect.shrink(4.0);
                                if let Some(path) = sticker_paths.get(sticker_id) {
                                    let img = Image::new(file_uri(path))
                                        .fit_to_exact_size(inner_rect.size());
                                    let paint_rect = img
                                        .load_and_calc_size(ui, inner_rect.size())
                                        .map(|sz| Rect::from_center_size(inner_rect.center(), sz))
                                        .unwrap_or(inner_rect);
                                    img.paint_at(ui, paint_rect);
                                } else {
                                    ui.painter().text(
                                        inner_rect.center(),
                                        Align2::CENTER_CENTER,
                                        format!("#{sticker_id}"),
                                        FontId::proportional(11.0),
                                        palette.muted_text,
                                    );
                                }

                                if resp.clicked() {
                                    clicked_sticker = Some((
                                        active_pack.package_id.clone(),
                                        sticker_id.clone(),
                                        active_pack.version.clone(),
                                        active_pack.stkopt.clone(),
                                    ));
                                }

                                if (idx + 1) % cols == 0 {
                                    ui.end_row();
                                }
                            }
                        });
                });
        });

    if let Some(idx) = next_pack_idx {
        *selected_pack_idx = idx;
    }

    if refresh_packs {
        on_cmd(UiCommand::RefreshStickerPacks);
    }

    if let Some((package_id, sticker_id, version, stkopt)) = clicked_sticker {
        on_cmd(UiCommand::SendSticker {
            chat_mid: chat_mid.to_string(),
            package_id,
            sticker_id,
            version,
            stkopt,
        });
        close_drawer = true;
    }

    if close_drawer {
        *open = false;
    }
}
