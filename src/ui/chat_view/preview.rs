use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;

use egui::{
    epaint::Shadow, vec2, Align, Align2, Area, Button, Color32, Context, CornerRadius, CursorIcon,
    Frame, Id, Image, Key, Label, Layout, Margin, Modifiers, Order, RichText, ScrollArea, Sense,
    Stroke, UiBuilder, Window,
};
use tracing::warn;

use crate::ui::icons::{self, IconKind};
use crate::ui::theme::LinePalette;
use crate::ui::{file_uri, ToastKind};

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
