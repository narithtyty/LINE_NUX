use std::process::Command;

use anyhow::{bail, Context, Result};
use egui::load::TexturePoll;
use egui::{
    vec2, Button, Color32, CornerRadius, CursorIcon, Frame, Id, Image, Label, Margin,
    RichText, ScrollArea, Sense, Stroke, Ui, UiBuilder, Vec2,
};
use serde_json::Value;
use tracing::warn;

use crate::domain::{extract_flex_plain_text, UiCommand};
use crate::ui::theme::LinePalette;
use crate::ui::ToastKind;

const MAX_FLEX_RENDER_DEPTH: usize = 24;

/// Parse a CSS-style hex color string (`#RGB`, `#RRGGBB`, or `#RRGGBBAA`) into an `egui::Color32`.
pub fn parse_hex_color(hex: &str) -> Option<Color32> {
    let raw = hex.trim().strip_prefix('#')?;
    match raw.len() {
        3 => {
            let r = u8::from_str_radix(&raw[0..1], 16).ok()?;
            let g = u8::from_str_radix(&raw[1..2], 16).ok()?;
            let b = u8::from_str_radix(&raw[2..3], 16).ok()?;
            Some(Color32::from_rgb(r * 17, g * 17, b * 17))
        }
        6 => {
            let r = u8::from_str_radix(&raw[0..2], 16).ok()?;
            let g = u8::from_str_radix(&raw[2..4], 16).ok()?;
            let b = u8::from_str_radix(&raw[4..6], 16).ok()?;
            Some(Color32::from_rgb(r, g, b))
        }
        8 => {
            let r = u8::from_str_radix(&raw[0..2], 16).ok()?;
            let g = u8::from_str_radix(&raw[2..4], 16).ok()?;
            let b = u8::from_str_radix(&raw[4..6], 16).ok()?;
            let a = u8::from_str_radix(&raw[6..8], 16).ok()?;
            Some(Color32::from_rgba_unmultiplied(r, g, b, a))
        }
        _ => None,
    }
}

/// Return `true` only for safe `http://` or `https://` URLs with no control characters
/// or whitespace (blocking `file://`, `javascript:`, `data:`, and shell-injection payloads).
pub fn is_safe_http_url(url: &str) -> bool {
    let trimmed = url.trim();
    if trimmed.is_empty() || trimmed.len() > 2048 {
        return false;
    }
    if trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return false;
    }
    let rest = if let Some(r) = trimmed.strip_prefix("https://") {
        r
    } else if let Some(r) = trimmed.strip_prefix("http://") {
        r
    } else {
        return false;
    };
    !rest.is_empty() && !rest.starts_with('/')
}

/// Validate `url` with [`is_safe_http_url`] and open it via `xdg-open` on Linux.
pub fn open_external_url(url: &str) -> Result<()> {
    let trimmed = url.trim();
    if !is_safe_http_url(trimmed) {
        bail!("ลิงก์ไม่ปลอดภัยหรือไม่รองรับ (รองรับเฉพาะ http/https)");
    }
    Command::new("xdg-open")
        .arg(trimmed)
        .spawn()
        .with_context(|| format!("failed to launch xdg-open for {trimmed}"))?;
    Ok(())
}

/// Render a LINE Flex Message (`bubble` or `carousel`) natively using `egui` widgets.
#[allow(clippy::too_many_arguments)]
pub fn render_flex_message(
    ui: &mut Ui,
    chat_mid: &str,
    alt_text: &str,
    flex_json: &str,
    max_width: f32,
    palette: &LinePalette,
    on_cmd: &mut dyn FnMut(UiCommand),
    on_toast: &mut dyn FnMut(String, ToastKind),
) {
    let plain_copy = extract_flex_plain_text(alt_text, flex_json);
    let parsed = serde_json::from_str::<Value>(flex_json).ok();
    let root = parsed.as_ref().map(|v| {
        if v.get("type").and_then(Value::as_str) == Some("flex") {
            v.get("contents").unwrap_or(v)
        } else {
            v
        }
    });

    let scope_resp = ui.scope(|ui| match root.and_then(|v| v.get("type").and_then(Value::as_str)) {
        Some("bubble") => {
            if let Some(bubble) = root {
                let card_w = (max_width - 2.0).clamp(96.0, 340.0);
                render_bubble(ui, chat_mid, bubble, card_w, palette, on_cmd, on_toast);
            }
        }
        Some("carousel") => {
            let bubbles = root
                .and_then(|v| v.get("contents"))
                .and_then(Value::as_array);
            if let Some(items) = bubbles.filter(|a| !a.is_empty()) {
                let scroll_max_w = max_width.clamp(96.0, 520.0);
                let item_w = 270.0_f32.min((scroll_max_w - 16.0).max(96.0));
                ui.set_max_width(scroll_max_w);
                ScrollArea::horizontal()
                    .id_salt((
                        "flex_carousel",
                        chat_mid,
                        alt_text.len(),
                        items.len(),
                        flex_json.len(),
                    ))
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        ui.horizontal_top(|ui| {
                            ui.spacing_mut().item_spacing.x = 10.0;
                            for bubble in items.iter().take(12) {
                                render_bubble(
                                    ui, chat_mid, bubble, item_w, palette, on_cmd, on_toast,
                                );
                            }
                        });
                    });
            } else {
                render_fallback_card(ui, alt_text, max_width, palette);
            }
        }
        _ => {
            render_fallback_card(ui, alt_text, max_width, palette);
        }
    });

    scope_resp.response.context_menu(|ui| {
        if ui.button("คัดลอกข้อความในการ์ด").clicked() {
            let copy_text = if !plain_copy.is_empty() {
                plain_copy.clone()
            } else if !alt_text.trim().is_empty() {
                alt_text.trim().to_string()
            } else {
                "[Flex Message]".to_string()
            };
            ui.ctx().copy_text(copy_text);
            on_toast("คัดลอกข้อความในการ์ดแล้ว".to_string(), ToastKind::Info);
            ui.close_menu();
        }
    });
}

fn render_fallback_card(ui: &mut Ui, alt_text: &str, max_width: f32, palette: &LinePalette) {
    let label = if !alt_text.trim().is_empty() {
        alt_text.trim()
    } else {
        "[Flex Message]"
    };
    Frame::new()
        .fill(palette.card_bg)
        .stroke(Stroke::new(1.0_f32, palette.border))
        .corner_radius(CornerRadius::same(12))
        .inner_margin(Margin::symmetric(14, 10))
        .show(ui, |ui| {
            ui.set_max_width(max_width.clamp(120.0, 340.0));
            ui.label(
                RichText::new("Flex Message")
                    .size(10.5)
                    .strong()
                    .color(palette.muted_text),
            );
            ui.add_space(4.0);
            ui.add(
                Label::new(RichText::new(label).color(palette.primary_text))
                    .wrap()
                    .selectable(true),
            );
        });
}

#[allow(clippy::too_many_arguments)]
fn render_bubble(
    ui: &mut Ui,
    chat_mid: &str,
    bubble: &Value,
    card_w: f32,
    palette: &LinePalette,
    on_cmd: &mut dyn FnMut(UiCommand),
    on_toast: &mut dyn FnMut(String, ToastKind),
) {
    let styles = bubble.get("styles");
    let frame = Frame::new()
        .fill(palette.card_bg)
        .stroke(Stroke::new(1.0_f32, palette.border))
        .corner_radius(CornerRadius::same(12))
        .inner_margin(Margin::same(0));

    frame.show(ui, |ui| {
        ui.set_width(card_w);
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 0.0;

            if let Some(header) = bubble.get("header") {
                let bg = section_bg(header, styles.and_then(|s| s.get("header")));
                render_bubble_section(
                    ui,
                    chat_mid,
                    header,
                    card_w,
                    bg,
                    Margin::symmetric(12, 10),
                    palette,
                    on_cmd,
                    on_toast,
                );
            }

            if let Some(hero) = bubble.get("hero") {
                render_hero(ui, chat_mid, hero, card_w, palette, on_cmd, on_toast);
            }

            if let Some(body) = bubble.get("body") {
                let bg = section_bg(body, styles.and_then(|s| s.get("body")));
                render_bubble_section(
                    ui,
                    chat_mid,
                    body,
                    card_w,
                    bg,
                    Margin::symmetric(12, 10),
                    palette,
                    on_cmd,
                    on_toast,
                );
            }

            if let Some(footer) = bubble.get("footer") {
                ui.separator();
                let bg = section_bg(footer, styles.and_then(|s| s.get("footer")));
                render_bubble_section(
                    ui,
                    chat_mid,
                    footer,
                    card_w,
                    bg,
                    Margin::symmetric(12, 10),
                    palette,
                    on_cmd,
                    on_toast,
                );
            }
        });
    });
}

fn section_bg(section: &Value, style: Option<&Value>) -> Option<Color32> {
    section
        .get("backgroundColor")
        .and_then(Value::as_str)
        .and_then(parse_hex_color)
        .or_else(|| {
            style
                .and_then(|s| s.get("backgroundColor"))
                .and_then(Value::as_str)
                .and_then(parse_hex_color)
        })
}

#[allow(clippy::too_many_arguments)]
fn render_bubble_section(
    ui: &mut Ui,
    chat_mid: &str,
    section: &Value,
    card_w: f32,
    bg_override: Option<Color32>,
    default_margin: Margin,
    palette: &LinePalette,
    on_cmd: &mut dyn FnMut(UiCommand),
    on_toast: &mut dyn FnMut(String, ToastKind),
) {
    let effective_bg = bg_override.unwrap_or(palette.card_bg);
    let margin = section
        .get("paddingAll")
        .and_then(parse_px_or_keyword)
        .map(|px| Margin::same(px.clamp(0.0, 28.0) as i8))
        .unwrap_or(default_margin);

    let mut frame = Frame::new().inner_margin(margin);
    if let Some(bg) = bg_override {
        frame = frame.fill(bg);
    }

    frame.show(ui, |ui| {
        let inner_w = (card_w - f32::from(margin.left + margin.right)).max(40.0);
        ui.set_min_width(inner_w);
        ui.set_max_width(inner_w);
        render_box_contents(
            ui,
            chat_mid,
            section,
            effective_bg,
            palette,
            on_cmd,
            on_toast,
            0,
        );
    });
}

fn render_remote_flex_image(
    ui: &mut Ui,
    url: &str,
    max_size: Vec2,
    corner_radius: CornerRadius,
    is_icon: bool,
    palette: &LinePalette,
) {
    let trimmed = url.trim();
    let size_id = Id::new(("lazy_flex_img_size", trimmed));
    let remembered_size = if is_icon {
        max_size
    } else {
        let raw = ui
            .ctx()
            .data(|d| d.get_temp::<Vec2>(size_id))
            .unwrap_or_else(|| vec2(max_size.x.min(220.0), max_size.y.min(130.0)));
        if raw.x > 0.0 && raw.y > 0.0 {
            let scale = (max_size.x / raw.x).min(max_size.y / raw.y).min(1.0);
            raw * scale
        } else {
            vec2(max_size.x.min(220.0), max_size.y.min(130.0))
        }
    };
    let available = ui.available_rect_before_wrap();
    let anchor = if ui.layout().prefer_right_to_left() {
        egui::Align2::RIGHT_TOP
    } else {
        egui::Align2::LEFT_TOP
    };
    let candidate_rect = anchor.align_size_within_rect(remembered_size, available);
    if !crate::ui::is_rect_near_viewport(
        candidate_rect,
        ui.clip_rect(),
        crate::ui::LAZY_IMAGE_PRELOAD_MARGIN_PX,
    ) {
        let (rect, _) = ui.allocate_exact_size(remembered_size, Sense::hover());
        if !is_icon {
            ui.painter()
                .rect_filled(rect, corner_radius, palette.surface_subtle);
        }
        return;
    }

    match Image::new(trimmed).load_for_size(ui.ctx(), max_size) {
        Ok(TexturePoll::Ready { texture }) => {
            if !is_icon && texture.size.x > 1.0 && texture.size.y > 1.0 {
                ui.ctx()
                    .data_mut(|d| d.insert_temp(size_id, texture.size));
            }
            let widget = if is_icon {
                Image::new(trimmed)
                    .fit_to_exact_size(max_size)
                    .corner_radius(corner_radius)
            } else {
                Image::new(trimmed)
                    .fit_to_original_size(1.0)
                    .max_width(max_size.x)
                    .max_height(max_size.y)
                    .corner_radius(corner_radius)
            };
            ui.add(widget);
        }
        Ok(TexturePoll::Pending { .. }) => {
            if is_icon {
                ui.allocate_exact_size(max_size, Sense::hover());
            } else {
                Frame::new()
                    .fill(palette.surface_subtle)
                    .stroke(Stroke::new(1.0_f32, palette.border))
                    .corner_radius(corner_radius)
                    .inner_margin(Margin::symmetric(10, 8))
                    .show(ui, |ui| {
                        ui.set_min_size(vec2(max_size.x.min(120.0), 48.0_f32.min(max_size.y)));
                        ui.set_max_height(48.0_f32.min(max_size.y));
                        ui.centered_and_justified(|ui| {
                            ui.spinner();
                        });
                    });
            }
        }
        Err(_) => {
            if is_icon {
                return;
            }
            let resp = ui
                .scope_builder(UiBuilder::new().sense(Sense::click()), |ui| {
                    Frame::new()
                        .fill(palette.surface_subtle)
                        .stroke(Stroke::new(1.0_f32, palette.border))
                        .corner_radius(corner_radius)
                        .inner_margin(Margin::symmetric(10, 6))
                        .show(ui, |ui| {
                            ui.label(
                                RichText::new("ไม่สามารถโหลดรูปภาพได้ • ลองใหม่")
                                    .small()
                                    .color(palette.muted_text),
                            );
                        });
                })
                .response
                .on_hover_cursor(CursorIcon::PointingHand)
                .on_hover_text("คลิกเพื่อลองโหลดรูปภาพใหม่");
            if resp.clicked() {
                ui.ctx().forget_image(trimmed);
                ui.ctx().request_repaint();
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn render_hero(
    ui: &mut Ui,
    chat_mid: &str,
    hero: &Value,
    card_w: f32,
    palette: &LinePalette,
    on_cmd: &mut dyn FnMut(UiCommand),
    on_toast: &mut dyn FnMut(String, ToastKind),
) {
    match hero.get("type").and_then(Value::as_str) {
        Some("image") => {
            if let Some(url) = hero.get("url").and_then(Value::as_str) {
                if is_safe_http_url(url) {
                    render_remote_flex_image(
                        ui,
                        url,
                        vec2(card_w, 200.0),
                        CornerRadius::same(4),
                        false,
                        palette,
                    );
                }
            }
        }
        Some("box") => {
            let bg = section_bg(hero, None);
            render_bubble_section(
                ui,
                chat_mid,
                hero,
                card_w,
                bg,
                Margin::symmetric(12, 8),
                palette,
                on_cmd,
                on_toast,
            );
        }
        _ => {}
    }
}

#[allow(clippy::too_many_arguments)]
fn render_flex_component(
    ui: &mut Ui,
    chat_mid: &str,
    comp: &Value,
    parent_bg: Color32,
    palette: &LinePalette,
    on_cmd: &mut dyn FnMut(UiCommand),
    on_toast: &mut dyn FnMut(String, ToastKind),
    depth: usize,
) {
    if depth > MAX_FLEX_RENDER_DEPTH {
        return;
    }

    let comp_type = comp.get("type").and_then(Value::as_str).unwrap_or("");
    match comp_type {
        "box" => {
            let bg_opt = comp
                .get("backgroundColor")
                .and_then(Value::as_str)
                .and_then(parse_hex_color);
            let effective_bg = bg_opt.unwrap_or(parent_bg);
            let corner = comp
                .get("cornerRadius")
                .and_then(parse_px_or_keyword)
                .map(|v| CornerRadius::same(v.clamp(0.0, 24.0) as u8))
                .unwrap_or(CornerRadius::ZERO);
            let padding = comp
                .get("paddingAll")
                .and_then(parse_px_or_keyword)
                .map(|v| Margin::same(v.clamp(0.0, 24.0) as i8))
                .unwrap_or(Margin::ZERO);

            if bg_opt.is_some() || padding != Margin::ZERO || corner != CornerRadius::ZERO {
                let mut frame = Frame::new().corner_radius(corner).inner_margin(padding);
                if let Some(bg) = bg_opt {
                    frame = frame.fill(bg);
                }
                frame.show(ui, |ui| {
                    render_box_contents(
                        ui,
                        chat_mid,
                        comp,
                        effective_bg,
                        palette,
                        on_cmd,
                        on_toast,
                        depth + 1,
                    );
                });
            } else {
                render_box_contents(
                    ui,
                    chat_mid,
                    comp,
                    effective_bg,
                    palette,
                    on_cmd,
                    on_toast,
                    depth + 1,
                );
            }
        }
        "text" => {
            let text_content = extract_text_component_string(comp);
            if text_content.is_empty() {
                return;
            }
            let size = flex_font_size(comp.get("size").and_then(Value::as_str));
            let is_bold = comp.get("weight").and_then(Value::as_str) == Some("bold");
            let decoration = comp.get("decoration").and_then(Value::as_str);
            let explicit_color = comp
                .get("color")
                .and_then(Value::as_str)
                .and_then(parse_hex_color);
            let color = resolve_readable_color(explicit_color, parent_bg, palette);

            let mut rt = RichText::new(text_content).size(size).color(color);
            if is_bold {
                rt = rt.strong();
            }
            match decoration {
                Some("underline") => rt = rt.underline(),
                Some("line-through") => rt = rt.strikethrough(),
                _ => {}
            }

            let wrap = comp.get("wrap").and_then(Value::as_bool).unwrap_or(true);
            let mut label = Label::new(rt).selectable(true);
            if wrap {
                label = label.wrap();
            } else {
                label = label.truncate();
            }
            ui.add(label);
        }
        "separator" => {
            ui.add_space(2.0);
            ui.separator();
            ui.add_space(2.0);
        }
        "spacer" => {
            let space = flex_spacing(comp.get("size").and_then(Value::as_str)).max(4.0);
            ui.add_space(space);
        }
        "filler" => {
            ui.add_space(6.0);
        }
        "image" => {
            if let Some(url) = comp.get("url").and_then(Value::as_str) {
                if is_safe_http_url(url) {
                    let max_w = flex_image_size(comp.get("size").and_then(Value::as_str))
                        .min(ui.available_width().max(48.0));
                    render_remote_flex_image(
                        ui,
                        url,
                        vec2(max_w, 180.0),
                        CornerRadius::same(6),
                        false,
                        palette,
                    );
                }
            }
        }
        "icon" => {
            if let Some(url) = comp.get("url").and_then(Value::as_str) {
                if is_safe_http_url(url) {
                    let dim = flex_font_size(comp.get("size").and_then(Value::as_str));
                    render_remote_flex_image(
                        ui,
                        url,
                        vec2(dim, dim),
                        CornerRadius::ZERO,
                        true,
                        palette,
                    );
                }
            }
        }
        "button" => {
            let action = comp.get("action");
            let label = action
                .and_then(|a| a.get("label"))
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("ดำเนินการ");
            let style = comp.get("style").and_then(Value::as_str).unwrap_or("link");
            let custom_color = comp
                .get("color")
                .and_then(Value::as_str)
                .and_then(parse_hex_color);

            let btn = match style {
                "primary" => {
                    let fill = custom_color.unwrap_or(palette.accent);
                    let fg = contrasting_text_on(fill);
                    Button::new(RichText::new(label).strong().color(fg))
                        .fill(fill)
                        .corner_radius(CornerRadius::same(8))
                        .min_size(vec2(ui.available_width().clamp(60.0, 120.0), 32.0))
                }
                "secondary" => {
                    let fill = custom_color.unwrap_or(palette.surface_subtle);
                    let fg = contrasting_text_on(fill);
                    Button::new(RichText::new(label).strong().color(fg))
                        .fill(fill)
                        .stroke(Stroke::new(1.0_f32, palette.border))
                        .corner_radius(CornerRadius::same(8))
                        .min_size(vec2(ui.available_width().clamp(60.0, 120.0), 32.0))
                }
                _ => {
                    let fg = custom_color
                        .map(|c| resolve_readable_color(Some(c), parent_bg, palette))
                        .unwrap_or(palette.accent);
                    Button::new(RichText::new(label).strong().color(fg))
                        .fill(Color32::TRANSPARENT)
                        .stroke(Stroke::NONE)
                        .min_size(vec2(ui.available_width().clamp(60.0, 100.0), 28.0))
                }
            };

            if ui.add(btn).clicked() {
                if let Some(act) = action {
                    dispatch_flex_action(chat_mid, act, on_cmd, on_toast);
                }
            }
        }
        _ => {}
    }
}

#[allow(clippy::too_many_arguments)]
fn render_box_contents(
    ui: &mut Ui,
    chat_mid: &str,
    box_val: &Value,
    bg: Color32,
    palette: &LinePalette,
    on_cmd: &mut dyn FnMut(UiCommand),
    on_toast: &mut dyn FnMut(String, ToastKind),
    depth: usize,
) {
    let Some(contents) = box_val.get("contents").and_then(Value::as_array) else {
        return;
    };
    let layout = box_val
        .get("layout")
        .and_then(Value::as_str)
        .unwrap_or("vertical");
    let spacing = flex_spacing(box_val.get("spacing").and_then(Value::as_str));

    match layout {
        "horizontal" | "baseline" => {
            ui.horizontal_wrapped(|ui| {
                if spacing > 0.0 {
                    ui.spacing_mut().item_spacing.x = spacing;
                }
                for child in contents {
                    render_flex_component(
                        ui, chat_mid, child, bg, palette, on_cmd, on_toast, depth,
                    );
                }
            });
        }
        _ => {
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = if spacing > 0.0 { spacing } else { 4.0 };
                for child in contents {
                    render_flex_component(
                        ui, chat_mid, child, bg, palette, on_cmd, on_toast, depth,
                    );
                }
            });
        }
    }
}

fn dispatch_flex_action(
    chat_mid: &str,
    action: &Value,
    on_cmd: &mut dyn FnMut(UiCommand),
    on_toast: &mut dyn FnMut(String, ToastKind),
) {
    let action_type = action.get("type").and_then(Value::as_str).unwrap_or("");
    match action_type {
        "uri" => {
            if let Some(uri) = action.get("uri").and_then(Value::as_str) {
                if let Err(err) = open_external_url(uri) {
                    warn!("Failed to open Flex URI {uri}: {err}");
                    on_toast(format!("เปิดลิงก์ไม่สำเร็จ: {err}"), ToastKind::Error);
                }
            }
        }
        "message" => {
            let text = action
                .get("text")
                .and_then(Value::as_str)
                .or_else(|| action.get("label").and_then(Value::as_str))
                .unwrap_or("")
                .trim()
                .to_string();
            if !text.is_empty() && !chat_mid.is_empty() {
                on_cmd(UiCommand::SendText {
                    chat_mid: chat_mid.to_string(),
                    text,
                    reply_to_message_id: None,
                });
            }
        }
        "postback" => {
            on_toast("Postback action ยังไม่รองรับ".to_string(), ToastKind::Info);
        }
        _ => {
            on_toast("ปุ่มนี้ยังไม่รองรับบนเดสก์ท็อป".to_string(), ToastKind::Info);
        }
    }
}

fn extract_text_component_string(comp: &Value) -> String {
    if let Some(spans) = comp.get("contents").and_then(Value::as_array) {
        let mut combined = String::new();
        for span in spans {
            if let Some(t) = span.get("text").and_then(Value::as_str) {
                combined.push_str(t);
            }
        }
        if !combined.is_empty() {
            return combined;
        }
    }
    comp.get("text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

fn flex_font_size(size: Option<&str>) -> f32 {
    match size.unwrap_or("md") {
        "xxs" => 10.0,
        "xs" => 11.5,
        "sm" => 13.0,
        "md" => 14.5,
        "lg" => 16.5,
        "xl" => 19.0,
        "xxl" => 22.0,
        "3xl" => 26.0,
        "4xl" => 30.0,
        "5xl" => 36.0,
        other => other
            .trim_end_matches("px")
            .parse::<f32>()
            .ok()
            .map(|v| v.clamp(10.0, 38.0))
            .unwrap_or(14.5),
    }
}

fn flex_image_size(size: Option<&str>) -> f32 {
    match size.unwrap_or("md") {
        "xxs" => 32.0,
        "xs" => 48.0,
        "sm" => 64.0,
        "md" => 96.0,
        "lg" => 128.0,
        "xl" => 160.0,
        "xxl" => 200.0,
        "full" => 320.0,
        _ => 120.0,
    }
}

fn flex_spacing(spacing: Option<&str>) -> f32 {
    match spacing.unwrap_or("") {
        "none" => 0.0,
        "xs" => 2.0,
        "sm" => 4.0,
        "md" => 8.0,
        "lg" => 12.0,
        "xl" => 16.0,
        "xxl" => 20.0,
        other => other
            .trim_end_matches("px")
            .parse::<f32>()
            .ok()
            .map(|v| v.clamp(0.0, 28.0))
            .unwrap_or(0.0),
    }
}

fn parse_px_or_keyword(val: &Value) -> Option<f32> {
    let s = val.as_str()?.trim();
    match s {
        "none" => Some(0.0),
        "xs" => Some(4.0),
        "sm" => Some(6.0),
        "md" => Some(10.0),
        "lg" => Some(14.0),
        "xl" => Some(18.0),
        "xxl" => Some(22.0),
        _ => s.trim_end_matches("px").parse::<f32>().ok(),
    }
}

fn luminance(c: Color32) -> f32 {
    0.299 * f32::from(c.r()) + 0.587 * f32::from(c.g()) + 0.114 * f32::from(c.b())
}

fn contrasting_text_on(bg: Color32) -> Color32 {
    if luminance(bg) < 145.0 {
        Color32::WHITE
    } else {
        Color32::from_rgb(0x0F, 0x17, 0x2A)
    }
}

/// Ensure explicit Flex text colors remain legible against `bg` (especially in Dark Mode).
fn resolve_readable_color(
    explicit: Option<Color32>,
    bg: Color32,
    palette: &LinePalette,
) -> Color32 {
    let bg_lum = luminance(bg);
    match explicit {
        Some(c) => {
            let fg_lum = luminance(c);
            if (fg_lum - bg_lum).abs() < 48.0 {
                contrasting_text_on(bg)
            } else {
                c
            }
        }
        None => {
            if bg == palette.card_bg {
                palette.primary_text
            } else {
                contrasting_text_on(bg)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_hex_color_handles_rgb_rrggbb_rrggbbaa() {
        assert_eq!(parse_hex_color("#0f8"), Some(Color32::from_rgb(0x00, 0xFF, 0x88)));
        assert_eq!(
            parse_hex_color("#2563EB"),
            Some(Color32::from_rgb(0x25, 0x63, 0xEB))
        );
        assert_eq!(
            parse_hex_color(" #05966980 "),
            Some(Color32::from_rgba_unmultiplied(0x05, 0x96, 0x69, 0x80))
        );
        assert_eq!(parse_hex_color("2563EB"), None);
        assert_eq!(parse_hex_color("#12345"), None);
        assert_eq!(parse_hex_color("#GGGGGG"), None);
    }

    #[test]
    fn safe_http_url_allows_only_http_and_https() {
        assert!(is_safe_http_url("https://line.me/R/ti/p/@abc"));
        assert!(is_safe_http_url("http://example.com/path?x=1&y=2"));
        assert!(!is_safe_http_url("file:///etc/passwd"));
        assert!(!is_safe_http_url("javascript:alert(1)"));
        assert!(!is_safe_http_url("data:text/html,<h1>hi</h1>"));
        assert!(!is_safe_http_url("https://example.com/a\nb"));
        assert!(!is_safe_http_url("https://example.com/a b"));
        assert!(!is_safe_http_url("https://"));
        assert!(!is_safe_http_url(""));
    }
}
