use egui::{
    epaint::Shadow, vec2, Align, Button, CentralPanel, Color32, ColorImage, Context, CornerRadius,
    Frame, Layout, Margin, RichText, Stroke, TextureHandle, TextureOptions, TopBottomPanel,
};
use qrcode::{Color as QrColor, QrCode};

use crate::domain::{AuthState, UiCommand};
use crate::ui::icons::{self, IconKind};
use crate::ui::theme::LinePalette;

/// Cached GPU texture for the active QR login URL so we only regenerate when the URL changes.
#[derive(Default)]
pub struct QrTextureState {
    last_url: String,
    texture: Option<TextureHandle>,
}

impl QrTextureState {
    /// Ensure a crisp black-on-white QR texture exists for `url` with a 4-module quiet zone
    /// and 6px per module.
    pub fn ensure_texture(&mut self, ctx: &Context, url: &str) -> Option<&TextureHandle> {
        if url.is_empty() {
            return None;
        }
        if self.last_url == url && self.texture.is_some() {
            return self.texture.as_ref();
        }

        let code = QrCode::new(url.as_bytes()).ok()?;
        let modules = code.width();
        let quiet_zone = 4usize;
        let scale = 6usize;
        let total_modules = modules + quiet_zone * 2;
        let img_size = total_modules * scale;

        let mut pixels = vec![Color32::WHITE; img_size * img_size];
        for y in 0..modules {
            for x in 0..modules {
                if code[(x, y)] == QrColor::Dark {
                    let start_x = (x + quiet_zone) * scale;
                    let start_y = (y + quiet_zone) * scale;
                    for dy in 0..scale {
                        let row_offset = (start_y + dy) * img_size + start_x;
                        for dx in 0..scale {
                            if let Some(px) = pixels.get_mut(row_offset + dx) {
                                *px = Color32::BLACK;
                            }
                        }
                    }
                }
            }
        }

        let color_image = ColorImage {
            size: [img_size, img_size],
            pixels,
        };
        let handle = ctx.load_texture("line_qr_code", color_image, TextureOptions::NEAREST);
        self.last_url = url.to_string();
        self.texture = Some(handle);
        self.texture.as_ref()
    }

    pub fn clear(&mut self) {
        self.last_url.clear();
        self.texture = None;
    }
}

/// Format a PIN string with single spaces between characters for clear readability (e.g. `"4 8 2 9 1 0"`).
fn format_spaced_pin(pin: &str) -> String {
    let trimmed = pin.trim();
    let mut out = String::with_capacity(trimmed.len().saturating_mul(2));
    for (idx, ch) in trimmed.chars().enumerate() {
        if idx > 0 {
            out.push(' ');
        }
        out.push(ch);
    }
    out
}

/// Render the full-window login view while unauthenticated or during QR/PIN verification.
#[allow(clippy::too_many_arguments)]
pub fn render_login_view(
    ctx: &Context,
    auth_state: &AuthState,
    qr_url: Option<&str>,
    qr_state: &mut QrTextureState,
    is_mock: bool,
    dark_mode: bool,
    palette: &LinePalette,
    on_toggle_theme: &mut dyn FnMut(),
    on_cmd: &mut dyn FnMut(UiCommand),
) {
    TopBottomPanel::top("login_top_bar")
        .exact_height(52.0)
        .frame(
            Frame::new()
                .fill(palette.surface_bg)
                .inner_margin(Margin::symmetric(16, 0)),
        )
        .show(ctx, |ui| {
            let bar_rect = ui.max_rect().expand2(vec2(16.0, 0.0));
            ui.horizontal_centered(|ui| {
                ui.set_height(52.0);
                ui.label(
                    RichText::new("LINE_NUX")
                        .strong()
                        .size(16.0)
                        .color(palette.accent),
                );
                if is_mock {
                    Frame::new()
                        .fill(palette.warning_bg)
                        .corner_radius(CornerRadius::same(10))
                        .inner_margin(Margin::symmetric(8, 2))
                        .show(ui, |ui| {
                            ui.label(
                                RichText::new("MOCK DEMO MODE")
                                    .small()
                                    .strong()
                                    .color(palette.warning_text),
                            );
                        });
                }

                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let (icon, tooltip) = if dark_mode {
                        (IconKind::Sun, "สลับเป็นโหมดสว่าง")
                    } else {
                        (IconKind::Moon, "สลับเป็นโหมดมืด")
                    };
                    if icons::icon_button(ui, icon, 34.0, 18.0, tooltip, false, palette).clicked() {
                        on_toggle_theme();
                    }
                });
            });
            ui.painter().hline(
                bar_rect.x_range(),
                bar_rect.max.y - 0.5,
                Stroke::new(1.0_f32, palette.border),
            );
        });

    CentralPanel::default()
        .frame(Frame::central_panel(&ctx.style()).fill(palette.chat_bg))
        .show(ctx, |ui| {
            let available_h = ui.available_height();
            let top_pad = ((available_h - 460.0) * 0.4).max(20.0);
            ui.add_space(top_pad);

            ui.vertical_centered(|ui| {
                ui.set_max_width(420.0);

                Frame::new()
                    .fill(palette.card_bg)
                    .corner_radius(CornerRadius::same(16))
                    .stroke(Stroke::new(1.0_f32, palette.border))
                    .shadow(Shadow {
                        offset: [0, 8],
                        blur: 24,
                        spread: 0,
                        color: palette.shadow,
                    })
                    .inner_margin(Margin::symmetric(28, 24))
                    .show(ui, |ui| {
                        ui.vertical_centered(|ui| {
                            ui.label(
                                RichText::new("LINE_NUX")
                                    .strong()
                                    .size(32.0)
                                    .color(palette.accent),
                            );
                            ui.add_space(4.0);
                            ui.label(
                                RichText::new("Ubuntu Native LINE Client (Rust + egui)")
                                    .size(13.0)
                                    .color(palette.muted_text),
                            );
                            ui.add_space(14.0);

                            // Compact unofficial client warning banner.
                            Frame::new()
                                .fill(palette.warning_bg)
                                .corner_radius(CornerRadius::same(8))
                                .inner_margin(Margin::symmetric(12, 8))
                                .show(ui, |ui| {
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(
                                                "Unofficial client — เพื่อความปลอดภัยกรุณาใช้บัญชีทดสอบเท่านั้น",
                                            )
                                            .small()
                                            .color(palette.warning_text),
                                        )
                                        .wrap(),
                                    );
                                });

                            ui.add_space(20.0);

                            match auth_state {
                                AuthState::Initializing => {
                                    ui.spinner();
                                    ui.add_space(8.0);
                                    ui.label(
                                        RichText::new("กำลังตรวจสอบเซสชันเดิม...")
                                            .color(palette.muted_text),
                                    );
                                }

                                AuthState::LoggedOut | AuthState::Error(_) => {
                                    if let AuthState::Error(msg) = auth_state {
                                        Frame::new()
                                            .fill(palette.error_bg)
                                            .corner_radius(CornerRadius::same(8))
                                            .inner_margin(Margin::symmetric(12, 8))
                                            .show(ui, |ui| {
                                                ui.add(
                                                    egui::Label::new(
                                                        RichText::new(msg)
                                                            .small()
                                                            .color(palette.error_text),
                                                    )
                                                    .wrap(),
                                                );
                                            });
                                        ui.add_space(14.0);
                                    }

                                    let primary_btn = Button::new(
                                        RichText::new("เข้าสู่ระบบด้วย QR Code")
                                            .strong()
                                            .size(15.0)
                                            .color(palette.on_accent),
                                    )
                                    .fill(palette.accent)
                                    .corner_radius(CornerRadius::same(10))
                                    .min_size(vec2(240.0, 42.0));

                                    if ui.add(primary_btn).clicked() {
                                        on_cmd(UiCommand::StartQrLogin);
                                    }
                                }

                                AuthState::WaitingForQrScan => {
                                    if let Some(tex) =
                                        qr_url.and_then(|url| qr_state.ensure_texture(ctx, url))
                                    {
                                        Frame::new()
                                            .fill(Color32::WHITE)
                                            .corner_radius(CornerRadius::same(12))
                                            .stroke(Stroke::new(1.0_f32, palette.border))
                                            .inner_margin(Margin::same(10))
                                            .show(ui, |ui| {
                                                ui.image((tex.id(), vec2(240.0, 240.0)));
                                            });
                                    } else {
                                        ui.add_space(16.0);
                                        ui.spinner();
                                        ui.add_space(8.0);
                                        ui.label(
                                            RichText::new("กำลังสร้าง QR Code...")
                                                .color(palette.muted_text),
                                        );
                                        ui.add_space(16.0);
                                    }

                                    ui.add_space(14.0);
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(
                                                "เปิดแอป LINE บนมือถือแล้วสแกน QR Code",
                                            )
                                            .color(palette.primary_text),
                                        )
                                        .wrap(),
                                    );
                                    ui.add_space(12.0);
                                    if ui.button("สร้าง QR ใหม่").clicked() {
                                        qr_state.clear();
                                        on_cmd(UiCommand::StartQrLogin);
                                    }
                                }

                                AuthState::WaitingForPinVerification(pin) => {
                                    let spaced = format_spaced_pin(pin);
                                    Frame::new()
                                        .fill(palette.surface_subtle)
                                        .corner_radius(CornerRadius::same(12))
                                        .stroke(Stroke::new(1.5_f32, palette.accent))
                                        .inner_margin(Margin::symmetric(24, 16))
                                        .show(ui, |ui| {
                                            ui.label(
                                                RichText::new(spaced)
                                                    .monospace()
                                                    .strong()
                                                    .size(38.0)
                                                    .color(palette.accent),
                                            );
                                        });
                                    ui.add_space(14.0);
                                    ui.spinner();
                                    ui.add_space(8.0);
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(
                                                "กรุณากรอกรหัส PIN นี้บนแอป LINE ในมือถือของคุณ",
                                            )
                                            .color(palette.primary_text),
                                        )
                                        .wrap(),
                                    );
                                    ui.add_space(12.0);
                                    if ui.small_button("ยกเลิก / สร้าง QR ใหม่").clicked() {
                                        qr_state.clear();
                                        on_cmd(UiCommand::StartQrLogin);
                                    }
                                }

                                AuthState::LoggedIn { .. } => {
                                    ui.spinner();
                                    ui.add_space(8.0);
                                    ui.label(
                                        RichText::new("เข้าสู่ระบบสำเร็จ กำลังโหลดแชท...")
                                            .color(palette.accent)
                                            .strong(),
                                    );
                                }
                            }
                        });
                    });
            });
        });
}
