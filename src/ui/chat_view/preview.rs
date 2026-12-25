use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;

use egui::{
    epaint::Shadow, load::TexturePoll, vec2, Align, Align2, Area, Button, Color32, Context,
    CornerRadius, CursorIcon, Frame, Id, Image, Key, Label, LayerId, Layout, Margin, Modifiers,
    Order, Rect, RichText, ScrollArea, Sense, Stroke, UiBuilder, Vec2, Window,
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

/// Compute the image preview modal size constrained strictly within `screen_size`.
pub fn compute_preview_modal_size(screen_size: Vec2) -> Vec2 {
    let avail_w = (screen_size.x - 32.0).max(240.0);
    let avail_h = (screen_size.y - 32.0).max(220.0);
    let modal_w = (screen_size.x - 64.0)
        .min(960.0)
        .clamp(avail_w.min(360.0), avail_w);
    let modal_h = (screen_size.y - 64.0)
        .min(760.0)
        .clamp(avail_h.min(320.0), avail_h);
    vec2(modal_w, modal_h)
}

/// Compute the rendered image size in the preview viewport for a given `zoom` factor.
///
/// At 100% zoom (`1.0`), fits large images inside `viewport_size` preserving aspect ratio
/// without upscaling smaller images past 1:1. Scaling by `zoom` is continuous and monotonic.
pub fn compute_preview_display_size(original_size: Vec2, viewport_size: Vec2, zoom: f32) -> Vec2 {
    if original_size.x <= 0.0 || original_size.y <= 0.0 {
        return vec2(24.0, 24.0);
    }
    let vp_w = viewport_size.x.max(1.0);
    let vp_h = viewport_size.y.max(1.0);
    let fit_scale = (vp_w / original_size.x).min(vp_h / original_size.y).min(1.0);
    original_size * fit_scale * clamp_preview_zoom(zoom)
}

/// Cursor icon for the image preview pan area:
/// open hand when hovering a pannable (zoomed) image, grabbing while dragging.
pub fn preview_pan_cursor_icon(
    pannable: bool,
    pointer_over_viewport: bool,
    dragging: bool,
) -> Option<CursorIcon> {
    if !pannable {
        return None;
    }
    if dragging {
        Some(CursorIcon::Grabbing)
    } else if pointer_over_viewport {
        Some(CursorIcon::Grab)
    } else {
        None
    }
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

    if !ctx.wants_keyboard_input() {
        ctx.input_mut(|i| {
            if i.consume_key(Modifiers::NONE, Key::Plus)
                || i.consume_key(Modifiers::SHIFT, Key::Plus)
                || i.consume_key(Modifiers::NONE, Key::Equals)
                || i.consume_key(Modifiers::SHIFT, Key::Equals)
                || i.consume_key(Modifiers::COMMAND, Key::Plus)
                || i.consume_key(Modifiers::COMMAND, Key::Equals)
            {
                preview.zoom = clamp_preview_zoom(preview.zoom + 0.25);
            } else if i.consume_key(Modifiers::NONE, Key::Minus)
                || i.consume_key(Modifiers::COMMAND, Key::Minus)
            {
                preview.zoom = clamp_preview_zoom(preview.zoom - 0.25);
            } else if i.consume_key(Modifiers::NONE, Key::Num0)
                || i.consume_key(Modifiers::COMMAND, Key::Num0)
            {
                preview.zoom = 1.0;
            }
        });
    }

    let screen_rect = ctx.screen_rect();
    let mut close_requested = false;

    // Full-screen dark dim backdrop; clicking outside closes preview
    let backdrop_id = Id::new("image_preview_backdrop");
    Area::new(backdrop_id)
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
    ctx.move_to_top(LayerId::new(Order::Middle, backdrop_id));

    let modal_size = compute_preview_modal_size(screen_rect.size());
    let modal_w = modal_size.x;
    let modal_h = modal_size.y;
    let toolbar_h = 50.0;
    let raw_file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "image.png".to_string());
    let file_name = crate::media::display_file_name(&raw_file_name)
        .unwrap_or_else(|| "image.png".to_string());

    Window::new("image_preview_modal")
        .title_bar(false)
        .collapsible(false)
        .resizable(false)
        .order(Order::Foreground)
        .constrain_to(screen_rect)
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
            ui.spacing_mut().item_spacing.y = 0.0;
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
                    ui.set_width((modal_w - 28.0).max(160.0));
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
                            let save_id = ui.make_persistent_id("image_preview_save_btn");
                            let save_hovered = ui
                                .ctx()
                                .data(|d| d.get_temp::<Rect>(save_id))
                                .is_some_and(|r| ui.rect_contains_pointer(r));
                            let save_resp = ui
                                .scope_builder(
                                    UiBuilder::new()
                                        .id_salt("image_preview_save_btn")
                                        .sense(Sense::click()),
                                    |ui| {
                                        Frame::new()
                                            .fill(if save_hovered {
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
                            ui.ctx()
                                .data_mut(|d| d.insert_temp(save_id, save_resp.rect));

                            if save_resp.clicked() {
                                if !crate::media::is_non_empty_file(&path) {
                                    on_toast(
                                        "ไม่พบไฟล์รูปภาพในแคชแล้ว".to_string(),
                                        ToastKind::Error,
                                    );
                                } else {
                                    on_toast(
                                        "กำลังเปิดหน้าต่างบันทึกรูปภาพ...".to_string(),
                                        ToastKind::Info,
                                    );
                                    let src_path = path.clone();
                                    let suggested_name =
                                        crate::media::sanitize_save_filename(&file_name)
                                            .unwrap_or_else(|| "image.png".to_string());
                                    let default_dir = crate::media::default_save_directory();
                                    let tx = toast_tx.clone();
                                    let ctx_clone = ctx.clone();
                                    std::thread::spawn(move || {
                                        let mut dlg = rfd::FileDialog::new()
                                            .set_file_name(&suggested_name);
                                        if let Some(dir) = default_dir {
                                            dlg = dlg.set_directory(dir);
                                        }
                                        if let Some(dest) = dlg.save_file() {
                                            match crate::media::copy_file_atomic(&src_path, &dest) {
                                                Ok(()) => {
                                                    let saved_name = dest
                                                        .file_name()
                                                        .map(|n| n.to_string_lossy().into_owned())
                                                        .unwrap_or_else(|| "รูปภาพ".to_string());
                                                    let _ = tx.send((
                                                        format!("บันทึกรูปภาพสำเร็จ: {saved_name}"),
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
                (modal_w - 24.0).max(160.0),
                (modal_h - toolbar_h - 24.0).max(120.0),
            );
            let uri = file_uri(&path);
            let viewport_resp = Frame::new()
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
                        .drag_to_scroll(true)
                        .show(ui, |ui| {
                            match Image::new(&uri).load_for_size(ui.ctx(), viewport_size) {
                                Ok(TexturePoll::Ready { texture }) => {
                                    let display_size = compute_preview_display_size(
                                        texture.size,
                                        viewport_size,
                                        preview.zoom,
                                    );
                                    let canvas_size = vec2(
                                        display_size.x.max(viewport_size.x),
                                        display_size.y.max(viewport_size.y),
                                    );
                                    let pad_x = ((viewport_size.x - display_size.x) * 0.5).max(0.0);
                                    let pad_y = ((viewport_size.y - display_size.y) * 0.5).max(0.0);
                                    let (canvas_rect, _) =
                                        ui.allocate_exact_size(canvas_size, Sense::hover());
                                    let img_rect = Rect::from_min_size(
                                        canvas_rect.min + vec2(pad_x, pad_y),
                                        display_size,
                                    );
                                    Image::new((texture.id, texture.size))
                                        .fit_to_exact_size(display_size)
                                        .corner_radius(CornerRadius::same(8))
                                        .paint_at(ui, img_rect);

                                    // Hand cursor for panning the zoomed image; switches to
                                    // a grabbing hand while dragging.
                                    let pannable = canvas_size.x > viewport_size.x + 0.5
                                        || canvas_size.y > viewport_size.y + 0.5;
                                    let viewport_rect = ui.clip_rect();
                                    let (pointer_pos, primary_down, decidedly_dragging) =
                                        ui.input(|i| {
                                            (
                                                i.pointer.hover_pos(),
                                                i.pointer.primary_down(),
                                                i.pointer.is_decidedly_dragging(),
                                            )
                                        });
                                    let over_viewport = pointer_pos
                                        .is_some_and(|pos| viewport_rect.contains(pos));
                                    if let Some(icon) = preview_pan_cursor_icon(
                                        pannable,
                                        over_viewport,
                                        primary_down && decidedly_dragging,
                                    ) {
                                        ui.ctx().set_cursor_icon(icon);
                                    }
                                }
                                Ok(TexturePoll::Pending { .. }) => {
                                    let (rect, _) =
                                        ui.allocate_exact_size(viewport_size, Sense::hover());
                                    ui.allocate_new_ui(UiBuilder::new().max_rect(rect), |ui| {
                                        ui.centered_and_justified(|ui| {
                                            ui.horizontal(|ui| {
                                                ui.spinner();
                                                ui.label(
                                                    RichText::new("กำลังโหลดรูปภาพ...")
                                                        .color(palette.muted_text),
                                                );
                                            });
                                        });
                                    });
                                }
                                Err(_) => {
                                    let (rect, _) =
                                        ui.allocate_exact_size(viewport_size, Sense::hover());
                                    ui.allocate_new_ui(UiBuilder::new().max_rect(rect), |ui| {
                                        ui.centered_and_justified(|ui| {
                                            ui.vertical_centered(|ui| {
                                                ui.label(
                                                    RichText::new("ไม่สามารถเปิดรูปภาพนี้ได้")
                                                        .color(palette.error_text),
                                                );
                                                ui.add_space(8.0);
                                                if ui
                                                    .add(
                                                        Button::new(
                                                            RichText::new("ลองใหม่")
                                                                .strong()
                                                                .color(palette.on_accent),
                                                        )
                                                        .fill(palette.accent)
                                                        .corner_radius(CornerRadius::same(8)),
                                                    )
                                                    .on_hover_cursor(CursorIcon::PointingHand)
                                                    .clicked()
                                                {
                                                    ui.ctx().forget_image(&uri);
                                                    ui.ctx().request_repaint();
                                                }
                                            });
                                        });
                                    });
                                }
                            }
                        });
                });

            // Ctrl/Cmd + scroll wheel zoom while pointer is inside the preview viewport
            let vp_rect = viewport_resp.response.rect;
            let wheel_zoom_steps = ctx.input(|i| {
                let inside = i.pointer.hover_pos().is_some_and(|p| vp_rect.contains(p));
                if inside && (i.modifiers.ctrl || i.modifiers.command) {
                    if i.raw_scroll_delta.y > 0.0 {
                        1.0_f32
                    } else if i.raw_scroll_delta.y < 0.0 {
                        -1.0_f32
                    } else {
                        0.0_f32
                    }
                } else {
                    0.0_f32
                }
            });
            if wheel_zoom_steps != 0.0 {
                preview.zoom = clamp_preview_zoom(preview.zoom + wheel_zoom_steps * 0.25);
            }
        });

    if close_requested {
        preview.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{pos2, PointerButton, Shape};

    fn write_temp_png(dir: &Path, name: &str, width: u32, height: u32) -> PathBuf {
        let img = image::RgbaImage::from_fn(width, height, |x, y| {
            image::Rgba([(x % 255) as u8, (y % 255) as u8, 180, 255])
        });
        let path = dir.join(name);
        img.save(&path).expect("save temp png");
        path
    }

    fn textured_shape_rects(output: &egui::FullOutput) -> Vec<(Rect, Rect)> {
        let mut rects = Vec::new();
        for clipped in &output.shapes {
            let has_tex = match &clipped.shape {
                Shape::Mesh(mesh) => mesh.texture_id != egui::TextureId::default(),
                Shape::Rect(rect_shape) => {
                    rect_shape.fill_texture_id() != egui::TextureId::default()
                }
                _ => false,
            };
            if has_tex {
                rects.push((clipped.shape.visual_bounding_rect(), clipped.clip_rect));
            }
        }
        rects
    }

    #[test]
    fn compute_preview_modal_size_stays_inside_small_and_large_screens() {
        let large = compute_preview_modal_size(vec2(1920.0, 1080.0));
        assert_eq!(large, vec2(960.0, 760.0));

        let medium = compute_preview_modal_size(vec2(900.0, 640.0));
        assert_eq!(medium, vec2(836.0, 576.0));
        assert!(medium.x <= 900.0 - 32.0);
        assert!(medium.y <= 640.0 - 32.0);

        let small = compute_preview_modal_size(vec2(320.0, 260.0));
        assert_eq!(small, vec2(288.0, 228.0));
        assert!(small.x <= 320.0 - 32.0);
        assert!(small.y <= 260.0 - 32.0);

        let tiny = compute_preview_modal_size(vec2(260.0, 240.0));
        assert_eq!(tiny, vec2(240.0, 220.0));
    }

    #[test]
    fn compute_preview_display_size_is_monotonic_preserves_aspect_and_never_upscales_at_100() {
        let vp = vec2(800.0, 500.0);

        // Wide 2400x600 (4:1)
        let wide = vec2(2400.0, 600.0);
        let wide_100 = compute_preview_display_size(wide, vp, 1.0);
        let wide_125 = compute_preview_display_size(wide, vp, 1.25);
        let wide_200 = compute_preview_display_size(wide, vp, 2.0);
        assert!((wide_100.x - 800.0).abs() < 0.01);
        assert!((wide_100.y - 200.0).abs() < 0.01);
        assert!((wide_100.x / wide_100.y - 4.0).abs() < 0.001);
        assert!(wide_125.x > wide_100.x && wide_125.y > wide_100.y);
        assert!(wide_200.x > wide_125.x && wide_200.y > wide_125.y);
        assert!((wide_200.x - 1600.0).abs() < 0.01);

        // Standard 1200x900 (4:3) — height-constrained
        let std_img = vec2(1200.0, 900.0);
        let std_100 = compute_preview_display_size(std_img, vp, 1.0);
        let std_050 = compute_preview_display_size(std_img, vp, 0.5);
        let std_300 = compute_preview_display_size(std_img, vp, 3.0);
        assert!((std_100.y - 500.0).abs() < 0.01);
        assert!((std_100.x / std_100.y - 4.0 / 3.0).abs() < 0.001);
        assert!(std_050.x < std_100.x && std_300.x > std_100.x);

        // Small 200x150 — must NOT upscale past 1:1 at 100%
        let small = vec2(200.0, 150.0);
        let small_100 = compute_preview_display_size(small, vp, 1.0);
        assert!((small_100.x - 200.0).abs() < 0.01);
        assert!((small_100.y - 150.0).abs() < 0.01);
        let small_200 = compute_preview_display_size(small, vp, 2.0);
        assert!((small_200.x - 400.0).abs() < 0.01);
        assert!((small_200.y - 300.0).abs() < 0.01);

        // Degenerate zero size returns safe fallback
        assert_eq!(compute_preview_display_size(Vec2::ZERO, vp, 1.0), vec2(24.0, 24.0));
    }

    #[test]
    fn preview_modal_renders_wide_image_without_overflow_or_left_clipping() {
        let dir = tempfile::tempdir().expect("tempdir");
        let img_path = write_temp_png(dir.path(), "wide_preview.png", 800, 200);

        let ctx = Context::default();
        egui_extras::install_image_loaders(&ctx);
        let palette = LinePalette::for_theme(false);
        let (toast_tx, _toast_rx) = std::sync::mpsc::channel();
        let screen_rect = Rect::from_min_size(pos2(0.0, 0.0), vec2(720.0, 520.0));

        let mut preview = ImagePreviewState::default();
        preview.open(img_path);

        let run_until_loaded = |preview: &mut ImagePreviewState| -> (egui::FullOutput, Vec<(Rect, Rect)>) {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            loop {
                let raw = egui::RawInput {
                    screen_rect: Some(screen_rect),
                    ..Default::default()
                };
                let output = ctx.run(raw, |ctx| {
                    let mut on_toast = |_msg: String, _kind: ToastKind| {};
                    render_image_preview_modal(ctx, preview, &palette, &toast_tx, &mut on_toast);
                });
                let rects = textured_shape_rects(&output);
                if !rects.is_empty() {
                    return (output, rects);
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "preview modal image failed to load within timeout"
                );
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        };

        // 1. Zoom = 1.0: modal fits strictly inside screen_rect, image fits & is centered
        let (_out1, rects_1) = run_until_loaded(&mut preview);
        let modal_rect = ctx
            .memory(|m| m.area_rect(Id::new("image_preview_modal")))
            .expect("image_preview_modal area_rect should exist");
        assert!(
            modal_rect.min.x >= screen_rect.min.x - 1.0
                && modal_rect.min.y >= screen_rect.min.y - 1.0
                && modal_rect.max.x <= screen_rect.max.x + 1.0
                && modal_rect.max.y <= screen_rect.max.y + 1.0,
            "modal_rect {modal_rect:?} escaped screen_rect {screen_rect:?}"
        );
        let expected_size = compute_preview_modal_size(screen_rect.size());
        assert!(
            (modal_rect.width() - expected_size.x).abs() <= 2.0
                && (modal_rect.height() - expected_size.y).abs() <= 2.0,
            "expected modal size ~{expected_size:?}, got {:?}",
            modal_rect.size()
        );

        let (img_rect_1, clip_1) = rects_1[0];
        assert!(
            img_rect_1.min.x >= clip_1.min.x - 1.0 && img_rect_1.max.x <= clip_1.max.x + 1.0,
            "at zoom=1.0 wide image {img_rect_1:?} should fit inside clip {clip_1:?}"
        );
        assert!(
            (img_rect_1.center().x - clip_1.center().x).abs() <= 2.0,
            "at zoom=1.0 image should be horizontally centered: img={img_rect_1:?}, clip={clip_1:?}"
        );

        // 2. Zoom = 2.0: width doubles and left edge is NOT clipped to negative coordinates
        preview.zoom = 2.0;
        let (_out2, rects_2) = run_until_loaded(&mut preview);
        let (img_rect_2, clip_2) = rects_2[0];
        assert!(
            img_rect_2.width() > img_rect_1.width() * 1.9,
            "expected zoom=2.0 width ({}) ~2x zoom=1.0 width ({})",
            img_rect_2.width(),
            img_rect_1.width()
        );
        assert!(
            img_rect_2.min.x >= clip_2.min.x - 1.0,
            "zoomed wide image left edge {} must not be clipped left of viewport {}",
            img_rect_2.min.x,
            clip_2.min.x
        );
        assert!(
            img_rect_2.min.x >= modal_rect.min.x,
            "zoomed wide image left edge {} must be inside modal {}",
            img_rect_2.min.x,
            modal_rect.min.x
        );

        // 3. Keyboard zoom shortcuts (+, -, 0) and Ctrl+Scroll zoom
        let send_key = |key: Key, modifiers: Modifiers, preview: &mut ImagePreviewState| {
            let raw = egui::RawInput {
                screen_rect: Some(screen_rect),
                modifiers,
                events: vec![egui::Event::Key {
                    key,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers,
                }],
                ..Default::default()
            };
            let _ = ctx.run(raw, |ctx| {
                let mut on_toast = |_msg: String, _kind: ToastKind| {};
                render_image_preview_modal(ctx, preview, &palette, &toast_tx, &mut on_toast);
            });
        };
        send_key(Key::Num0, Modifiers::NONE, &mut preview);
        assert!((preview.zoom - 1.0).abs() < f32::EPSILON);
        send_key(Key::Equals, Modifiers::NONE, &mut preview);
        assert!((preview.zoom - 1.25).abs() < f32::EPSILON);
        send_key(Key::Minus, Modifiers::NONE, &mut preview);
        assert!((preview.zoom - 1.0).abs() < f32::EPSILON);

        let wheel_raw = egui::RawInput {
            screen_rect: Some(screen_rect),
            modifiers: Modifiers::CTRL,
            events: vec![
                egui::Event::PointerMoved(modal_rect.center()),
                egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta: vec2(0.0, 40.0),
                    modifiers: Modifiers::CTRL,
                },
            ],
            ..Default::default()
        };
        let _ = ctx.run(wheel_raw, |ctx| {
            let mut on_toast = |_msg: String, _kind: ToastKind| {};
            render_image_preview_modal(ctx, &mut preview, &palette, &toast_tx, &mut on_toast);
        });
        assert!(
            (preview.zoom - 1.25).abs() < f32::EPSILON,
            "expected Ctrl+scroll up to zoom to 1.25, got {}",
            preview.zoom
        );

        // Backdrop click outside modal closes preview
        let click_outside = pos2(4.0, 4.0);
        for pressed in [true, false] {
            let raw = egui::RawInput {
                screen_rect: Some(screen_rect),
                events: vec![
                    egui::Event::PointerMoved(click_outside),
                    egui::Event::PointerButton {
                        pos: click_outside,
                        button: PointerButton::Primary,
                        pressed,
                        modifiers: Modifiers::NONE,
                    },
                ],
                ..Default::default()
            };
            let _ = ctx.run(raw, |ctx| {
                let mut on_toast = |_msg: String, _kind: ToastKind| {};
                render_image_preview_modal(ctx, &mut preview, &palette, &toast_tx, &mut on_toast);
            });
        }
        assert!(preview.path.is_none());
    }

    #[test]
    fn preview_pan_cursor_shows_grab_only_when_pannable_and_hovered() {
        assert_eq!(preview_pan_cursor_icon(false, true, false), None);
        assert_eq!(preview_pan_cursor_icon(false, true, true), None);
        assert_eq!(
            preview_pan_cursor_icon(true, true, false),
            Some(CursorIcon::Grab)
        );
        assert_eq!(
            preview_pan_cursor_icon(true, true, true),
            Some(CursorIcon::Grabbing)
        );
        assert_eq!(
            preview_pan_cursor_icon(true, false, true),
            Some(CursorIcon::Grabbing)
        );
        assert_eq!(preview_pan_cursor_icon(true, false, false), None);
    }
}
