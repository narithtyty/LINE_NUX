use std::f32::consts::{PI, TAU};
use std::path::Path;
use std::sync::Arc;

use egui::{
    pos2, vec2, Align2, Color32, CornerRadius, CursorIcon, FontId, Galley, Image, Painter, Pos2,
    Rect, Response, Sense, Shape, Stroke, StrokeKind, Ui,
};

use crate::ui::chat_list::{avatar_color, initial_char};
use crate::ui::file_uri;
use crate::ui::theme::LinePalette;

/// Crisp pure-vector outline icon catalog rendered via `egui::Painter`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IconKind {
    Chat,
    Friends,
    Groups,
    Settings,
    Search,
    Close,
    Plus,
    MoreVertical,
    MoreHorizontal,
    Paperclip,
    Image,
    Screenshot,
    Smile,
    Sticker,
    Send,
    ChevronDown,
    ChevronLeft,
    Info,
    Copy,
    Download,
    ZoomIn,
    ZoomOut,
    Save,
    Refresh,
    Sun,
    Moon,
    SidebarToggle,
    Lock,
    Pin,
    Sliders,
    Keyboard,
    Shield,
    HardDrive,
    Check,
    CheckDouble,
    Bell,
    BellOff,
    Megaphone,
    Reply,
    Undo,
}

fn norm(rect: Rect, x: f32, y: f32) -> Pos2 {
    pos2(rect.left() + rect.width() * x, rect.top() + rect.height() * y)
}

fn arc_points(
    center: Pos2,
    rx: f32,
    ry: f32,
    start_rad: f32,
    end_rad: f32,
    steps: usize,
) -> Vec<Pos2> {
    let count = steps.max(2);
    let mut pts = Vec::with_capacity(count + 1);
    for i in 0..=count {
        let t = i as f32 / count as f32;
        let angle = start_rad + (end_rad - start_rad) * t;
        pts.push(pos2(
            center.x + rx * angle.cos(),
            center.y + ry * angle.sin(),
        ));
    }
    pts
}

/// Paint a crisp pure-vector outline icon scaled smoothly to `rect`.
pub fn paint_icon(
    painter: &Painter,
    rect: Rect,
    icon: IconKind,
    color: Color32,
    stroke_width: f32,
) {
    let s = rect.width().min(rect.height());
    let square = Rect::from_center_size(rect.center(), vec2(s, s));
    let stroke = Stroke::new(stroke_width, color);
    let p = |x: f32, y: f32| norm(square, x, y);

    match icon {
        IconKind::Chat => {
            // Rounded speech bubble with subtle bottom-left tail
            let pts = vec![
                p(0.24, 0.16),
                p(0.76, 0.16),
                p(0.86, 0.24),
                p(0.86, 0.64),
                p(0.76, 0.72),
                p(0.42, 0.72),
                p(0.20, 0.86),
                p(0.24, 0.70),
                p(0.14, 0.64),
                p(0.14, 0.24),
            ];
            painter.add(Shape::closed_line(pts, stroke));
            painter.line_segment([p(0.32, 0.38), p(0.68, 0.38)], stroke);
            painter.line_segment([p(0.32, 0.52), p(0.56, 0.52)], stroke);
        }

        IconKind::Friends => {
            painter.circle_stroke(p(0.50, 0.31), s * 0.17, stroke);
            let shoulders = arc_points(p(0.50, 0.88), s * 0.32, s * 0.28, PI * 1.12, PI * 1.88, 12);
            painter.add(Shape::line(shoulders, stroke));
        }

        IconKind::Groups => {
            // Primary person (left-center)
            painter.circle_stroke(p(0.39, 0.33), s * 0.145, stroke);
            let left_shoulders =
                arc_points(p(0.39, 0.85), s * 0.26, s * 0.23, PI * 1.12, PI * 1.88, 10);
            painter.add(Shape::line(left_shoulders, stroke));
            // Secondary person (right)
            let right_head = arc_points(p(0.66, 0.37), s * 0.12, s * 0.12, -PI * 0.45, PI * 0.45, 8);
            painter.add(Shape::line(right_head, stroke));
            let right_shoulders =
                arc_points(p(0.66, 0.85), s * 0.21, s * 0.20, PI * 1.50, PI * 1.92, 8);
            painter.add(Shape::line(right_shoulders, stroke));
        }

        IconKind::Settings => {
            let center = p(0.50, 0.50);
            painter.circle_stroke(center, s * 0.14, stroke);
            painter.circle_stroke(center, s * 0.28, stroke);
            for i in 0..8 {
                let angle = (i as f32) * (TAU / 8.0);
                let inner = pos2(
                    center.x + s * 0.28 * angle.cos(),
                    center.y + s * 0.28 * angle.sin(),
                );
                let outer = pos2(
                    center.x + s * 0.39 * angle.cos(),
                    center.y + s * 0.39 * angle.sin(),
                );
                painter.line_segment([inner, outer], stroke);
            }
        }

        IconKind::Search => {
            painter.circle_stroke(p(0.44, 0.44), s * 0.27, stroke);
            painter.line_segment([p(0.64, 0.64), p(0.86, 0.86)], stroke);
        }

        IconKind::Close => {
            painter.line_segment([p(0.22, 0.22), p(0.78, 0.78)], stroke);
            painter.line_segment([p(0.78, 0.22), p(0.22, 0.78)], stroke);
        }

        IconKind::Plus => {
            painter.line_segment([p(0.50, 0.18), p(0.50, 0.82)], stroke);
            painter.line_segment([p(0.18, 0.50), p(0.82, 0.50)], stroke);
        }

        IconKind::MoreVertical => {
            let r = (s * 0.075).max(1.25);
            painter.circle_filled(p(0.50, 0.22), r, color);
            painter.circle_filled(p(0.50, 0.50), r, color);
            painter.circle_filled(p(0.50, 0.78), r, color);
        }

        IconKind::MoreHorizontal => {
            let r = (s * 0.075).max(1.25);
            painter.circle_filled(p(0.22, 0.50), r, color);
            painter.circle_filled(p(0.50, 0.50), r, color);
            painter.circle_filled(p(0.78, 0.50), r, color);
        }

        IconKind::Paperclip => {
            // Diagonal paperclip loop
            let mut pts = Vec::new();
            pts.push(p(0.68, 0.34));
            pts.push(p(0.38, 0.64));
            pts.extend(arc_points(p(0.32, 0.58), s * 0.09, s * 0.09, PI * 0.25, PI * 1.25, 6));
            pts.push(p(0.64, 0.22));
            pts.extend(arc_points(p(0.72, 0.30), s * 0.14, s * 0.14, -PI * 0.75, PI * 0.25, 8));
            pts.push(p(0.42, 0.78));
            pts.extend(arc_points(p(0.30, 0.66), s * 0.17, s * 0.17, PI * 0.25, PI * 1.25, 8));
            pts.push(p(0.50, 0.34));
            painter.add(Shape::line(pts, stroke));
        }

        IconKind::Image => {
            let frame = Rect::from_min_max(p(0.14, 0.18), p(0.86, 0.82));
            painter.rect_stroke(
                frame,
                CornerRadius::same((s * 0.12).round() as u8),
                stroke,
                StrokeKind::Middle,
            );
            painter.circle_stroke(p(0.34, 0.38), s * 0.075, stroke);
            painter.add(Shape::line(
                vec![
                    p(0.16, 0.74),
                    p(0.40, 0.52),
                    p(0.56, 0.66),
                    p(0.70, 0.52),
                    p(0.84, 0.72),
                ],
                stroke,
            ));
        }

        IconKind::Screenshot => {
            // 4 corner crop brackets + small center dot
            painter.add(Shape::line(vec![p(0.16, 0.34), p(0.16, 0.16), p(0.34, 0.16)], stroke));
            painter.add(Shape::line(vec![p(0.66, 0.16), p(0.84, 0.16), p(0.84, 0.34)], stroke));
            painter.add(Shape::line(vec![p(0.84, 0.66), p(0.84, 0.84), p(0.66, 0.84)], stroke));
            painter.add(Shape::line(vec![p(0.34, 0.84), p(0.16, 0.84), p(0.16, 0.66)], stroke));
            painter.circle_stroke(p(0.50, 0.50), s * 0.11, stroke);
        }

        IconKind::Smile => {
            painter.circle_stroke(p(0.50, 0.50), s * 0.37, stroke);
            let eye_r = (s * 0.055).max(1.1);
            painter.circle_filled(p(0.37, 0.41), eye_r, color);
            painter.circle_filled(p(0.63, 0.41), eye_r, color);
            let smile = arc_points(p(0.50, 0.52), s * 0.18, s * 0.15, PI * 0.15, PI * 0.85, 10);
            painter.add(Shape::line(smile, stroke));
        }

        IconKind::Sticker => {
            // Folded square sticker outline
            let outer = vec![
                p(0.22, 0.16),
                p(0.78, 0.16),
                p(0.84, 0.22),
                p(0.84, 0.60),
                p(0.60, 0.84),
                p(0.22, 0.84),
                p(0.16, 0.78),
                p(0.16, 0.22),
            ];
            painter.add(Shape::closed_line(outer, stroke));
            painter.add(Shape::line(vec![p(0.60, 0.84), p(0.60, 0.60), p(0.84, 0.60)], stroke));
        }

        IconKind::Send => {
            // Crisp paper plane
            let plane = vec![
                p(0.14, 0.47),
                p(0.86, 0.16),
                p(0.65, 0.86),
                p(0.47, 0.56),
            ];
            painter.add(Shape::closed_line(plane, stroke));
            painter.line_segment([p(0.86, 0.16), p(0.47, 0.56)], stroke);
        }

        IconKind::ChevronDown => {
            painter.add(Shape::line(vec![p(0.22, 0.36), p(0.50, 0.66), p(0.78, 0.36)], stroke));
        }

        IconKind::ChevronLeft => {
            painter.add(Shape::line(vec![p(0.64, 0.22), p(0.34, 0.50), p(0.64, 0.78)], stroke));
        }

        IconKind::Info => {
            painter.circle_stroke(p(0.50, 0.50), s * 0.37, stroke);
            painter.circle_filled(p(0.50, 0.32), (s * 0.055).max(1.1), color);
            painter.line_segment([p(0.50, 0.45), p(0.50, 0.70)], stroke);
        }

        IconKind::Copy => {
            let front = Rect::from_min_max(p(0.36, 0.36), p(0.84, 0.84));
            painter.rect_stroke(
                front,
                CornerRadius::same((s * 0.09).round() as u8),
                stroke,
                StrokeKind::Middle,
            );
            painter.add(Shape::line(
                vec![
                    p(0.36, 0.64),
                    p(0.20, 0.64),
                    p(0.16, 0.60),
                    p(0.16, 0.20),
                    p(0.20, 0.16),
                    p(0.60, 0.16),
                    p(0.64, 0.20),
                    p(0.64, 0.36),
                ],
                stroke,
            ));
        }

        IconKind::Download => {
            painter.line_segment([p(0.50, 0.18), p(0.50, 0.64)], stroke);
            painter.add(Shape::line(vec![p(0.32, 0.48), p(0.50, 0.66), p(0.68, 0.48)], stroke));
            painter.add(Shape::line(
                vec![p(0.18, 0.68), p(0.18, 0.82), p(0.82, 0.82), p(0.82, 0.68)],
                stroke,
            ));
        }

        IconKind::ZoomIn => {
            painter.circle_stroke(p(0.44, 0.44), s * 0.27, stroke);
            painter.line_segment([p(0.64, 0.64), p(0.86, 0.86)], stroke);
            painter.line_segment([p(0.33, 0.44), p(0.55, 0.44)], stroke);
            painter.line_segment([p(0.44, 0.33), p(0.44, 0.55)], stroke);
        }

        IconKind::ZoomOut => {
            painter.circle_stroke(p(0.44, 0.44), s * 0.27, stroke);
            painter.line_segment([p(0.64, 0.64), p(0.86, 0.86)], stroke);
            painter.line_segment([p(0.33, 0.44), p(0.55, 0.44)], stroke);
        }

        IconKind::Save => {
            let outer = vec![
                p(0.18, 0.16),
                p(0.70, 0.16),
                p(0.84, 0.30),
                p(0.84, 0.84),
                p(0.18, 0.84),
            ];
            painter.add(Shape::closed_line(outer, stroke));
            painter.add(Shape::line(
                vec![p(0.32, 0.16), p(0.32, 0.38), p(0.64, 0.38), p(0.64, 0.16)],
                stroke,
            ));
            painter.add(Shape::line(
                vec![p(0.30, 0.84), p(0.30, 0.58), p(0.70, 0.58), p(0.70, 0.84)],
                stroke,
            ));
        }

        IconKind::Refresh => {
            let arc = arc_points(p(0.50, 0.50), s * 0.32, s * 0.32, -PI * 0.30, PI * 1.35, 16);
            painter.add(Shape::line(arc, stroke));
            painter.add(Shape::line(vec![p(0.66, 0.18), p(0.80, 0.28), p(0.66, 0.38)], stroke));
        }

        IconKind::Sun => {
            let center = p(0.50, 0.50);
            painter.circle_stroke(center, s * 0.18, stroke);
            for i in 0..8 {
                let angle = (i as f32) * (TAU / 8.0);
                let inner = pos2(
                    center.x + s * 0.27 * angle.cos(),
                    center.y + s * 0.27 * angle.sin(),
                );
                let outer = pos2(
                    center.x + s * 0.38 * angle.cos(),
                    center.y + s * 0.38 * angle.sin(),
                );
                painter.line_segment([inner, outer], stroke);
            }
        }

        IconKind::Moon => {
            let mut pts = arc_points(p(0.50, 0.50), s * 0.34, s * 0.34, PI * 0.22, PI * 1.42, 14);
            let inner = arc_points(p(0.62, 0.38), s * 0.26, s * 0.26, PI * 1.24, PI * 0.44, 10);
            pts.extend(inner);
            painter.add(Shape::closed_line(pts, stroke));
        }

        IconKind::SidebarToggle => {
            let frame = Rect::from_min_max(p(0.14, 0.18), p(0.86, 0.82));
            painter.rect_stroke(
                frame,
                CornerRadius::same((s * 0.12).round() as u8),
                stroke,
                StrokeKind::Middle,
            );
            painter.line_segment([p(0.39, 0.18), p(0.39, 0.82)], stroke);
            painter.line_segment([p(0.22, 0.36), p(0.31, 0.36)], stroke);
            painter.line_segment([p(0.22, 0.50), p(0.31, 0.50)], stroke);
        }

        IconKind::Lock => {
            let body = Rect::from_min_max(p(0.22, 0.46), p(0.78, 0.84));
            painter.rect_stroke(
                body,
                CornerRadius::same((s * 0.10).round() as u8),
                stroke,
                StrokeKind::Middle,
            );
            let mut shackle = vec![p(0.33, 0.46), p(0.33, 0.34)];
            shackle.extend(arc_points(p(0.50, 0.34), s * 0.17, s * 0.17, PI, TAU, 10));
            shackle.push(p(0.67, 0.46));
            painter.add(Shape::line(shackle, stroke));
        }

        IconKind::Pin => {
            painter.add(Shape::closed_line(
                vec![
                    p(0.48, 0.16),
                    p(0.84, 0.52),
                    p(0.72, 0.58),
                    p(0.56, 0.42),
                    p(0.42, 0.56),
                    p(0.42, 0.68),
                    p(0.32, 0.58),
                    p(0.44, 0.44),
                    p(0.58, 0.28),
                ],
                stroke,
            ));
            painter.line_segment([p(0.36, 0.64), p(0.18, 0.82)], stroke);
        }

        IconKind::Sliders => {
            let rows = [(0.26, 0.36), (0.50, 0.66), (0.74, 0.44)];
            for (y, knob_x) in rows {
                painter.line_segment([p(0.16, y), p(knob_x - 0.08, y)], stroke);
                painter.circle_stroke(p(knob_x, y), s * 0.08, stroke);
                painter.line_segment([p(knob_x + 0.08, y), p(0.84, y)], stroke);
            }
        }

        IconKind::Keyboard => {
            let frame = Rect::from_min_max(p(0.12, 0.24), p(0.88, 0.76));
            painter.rect_stroke(
                frame,
                CornerRadius::same((s * 0.10).round() as u8),
                stroke,
                StrokeKind::Middle,
            );
            for x in [0.24, 0.40, 0.56, 0.72] {
                painter.line_segment([p(x, 0.39), p(x + 0.06, 0.39)], stroke);
            }
            for x in [0.28, 0.44, 0.60] {
                painter.line_segment([p(x, 0.52), p(x + 0.06, 0.52)], stroke);
            }
            painter.line_segment([p(0.30, 0.64), p(0.70, 0.64)], stroke);
        }

        IconKind::Shield => {
            let pts = vec![
                p(0.50, 0.14),
                p(0.82, 0.26),
                p(0.80, 0.56),
                p(0.50, 0.86),
                p(0.20, 0.56),
                p(0.18, 0.26),
            ];
            painter.add(Shape::closed_line(pts, stroke));
            painter.add(Shape::line(vec![p(0.36, 0.50), p(0.46, 0.60), p(0.66, 0.38)], stroke));
        }

        IconKind::HardDrive => {
            let body = Rect::from_min_max(p(0.16, 0.54), p(0.84, 0.82));
            painter.rect_stroke(
                body,
                CornerRadius::same((s * 0.10).round() as u8),
                stroke,
                StrokeKind::Middle,
            );
            painter.add(Shape::line(
                vec![p(0.17, 0.56), p(0.26, 0.22), p(0.74, 0.22), p(0.83, 0.56)],
                stroke,
            ));
            painter.circle_filled(p(0.68, 0.68), (s * 0.055).max(1.1), color);
            painter.circle_filled(p(0.54, 0.68), (s * 0.055).max(1.1), color);
        }

        IconKind::Check => {
            painter.add(Shape::line(vec![p(0.20, 0.54), p(0.42, 0.74), p(0.82, 0.28)], stroke));
        }

        IconKind::CheckDouble => {
            painter.add(Shape::line(vec![p(0.12, 0.54), p(0.30, 0.72), p(0.64, 0.30)], stroke));
            painter.add(Shape::line(vec![p(0.40, 0.60), p(0.52, 0.72), p(0.86, 0.30)], stroke));
        }

        IconKind::Bell => {
            let mut dome = vec![p(0.22, 0.68), p(0.26, 0.44)];
            dome.extend(arc_points(p(0.50, 0.44), s * 0.24, s * 0.26, PI, TAU, 12));
            dome.push(p(0.78, 0.68));
            painter.add(Shape::line(dome, stroke));
            painter.line_segment([p(0.16, 0.68), p(0.84, 0.68)], stroke);
            let clapper = arc_points(p(0.50, 0.72), s * 0.10, s * 0.10, 0.0, PI, 8);
            painter.add(Shape::line(clapper, stroke));
        }

        IconKind::BellOff => {
            let mut dome = vec![p(0.22, 0.68), p(0.26, 0.44)];
            dome.extend(arc_points(p(0.50, 0.44), s * 0.24, s * 0.26, PI, TAU, 12));
            dome.push(p(0.78, 0.68));
            painter.add(Shape::line(dome, stroke));
            painter.line_segment([p(0.16, 0.68), p(0.84, 0.68)], stroke);
            let clapper = arc_points(p(0.50, 0.72), s * 0.10, s * 0.10, 0.0, PI, 8);
            painter.add(Shape::line(clapper, stroke));
            painter.line_segment([p(0.16, 0.16), p(0.84, 0.84)], stroke);
        }

        IconKind::Megaphone => {
            let body = vec![
                p(0.16, 0.40),
                p(0.42, 0.40),
                p(0.76, 0.20),
                p(0.76, 0.72),
                p(0.42, 0.56),
                p(0.16, 0.56),
            ];
            painter.add(Shape::closed_line(body, stroke));
            painter.add(Shape::line(
                vec![p(0.26, 0.56), p(0.34, 0.82), p(0.46, 0.78), p(0.40, 0.56)],
                stroke,
            ));
            let wave = arc_points(p(0.78, 0.46), s * 0.10, s * 0.14, -PI * 0.35, PI * 0.35, 6);
            painter.add(Shape::line(wave, stroke));
        }

        IconKind::Reply => {
            // Arrowhead pointing left at upper-left
            painter.add(Shape::line(
                vec![p(0.42, 0.24), p(0.18, 0.44), p(0.42, 0.64)],
                stroke,
            ));
            // Curved stem sweeping right and down
            let mut stem = vec![p(0.20, 0.44), p(0.56, 0.44)];
            stem.extend(arc_points(
                p(0.56, 0.72),
                s * 0.28,
                s * 0.28,
                -PI * 0.5,
                0.0,
                10,
            ));
            painter.add(Shape::line(stem, stroke));
        }

        IconKind::Undo => {
            // Counter-clockwise arc with arrowhead at upper-left
            painter.add(Shape::line(
                vec![p(0.22, 0.24), p(0.22, 0.46), p(0.44, 0.46)],
                stroke,
            ));
            let arc = arc_points(
                p(0.54, 0.56),
                s * 0.28,
                s * 0.28,
                -PI * 0.85,
                PI * 0.45,
                14,
            );
            painter.add(Shape::line(arc, stroke));
        }
    }
}

/// Rounded square icon button with smooth hover/active container and pointer cursor.
pub fn icon_button(
    ui: &mut Ui,
    icon: IconKind,
    box_size: f32,
    icon_size: f32,
    tooltip: &str,
    active: bool,
    palette: &LinePalette,
) -> Response {
    let (rect, mut resp) = ui.allocate_exact_size(vec2(box_size, box_size), Sense::click());
    let hovered = resp.hovered();

    let bg = if active {
        palette.selected_chat_bg
    } else if hovered {
        palette.hover_chat_bg
    } else {
        Color32::TRANSPARENT
    };

    if bg != Color32::TRANSPARENT {
        ui.painter()
            .rect_filled(rect, CornerRadius::same(10), bg);
    }

    let icon_color = if active {
        palette.accent
    } else if hovered {
        palette.primary_text
    } else {
        palette.muted_text
    };

    let icon_rect = Rect::from_center_size(rect.center(), vec2(icon_size, icon_size));
    paint_icon(ui.painter(), icon_rect, icon, icon_color, 1.6);

    resp = resp.on_hover_cursor(CursorIcon::PointingHand);
    if !tooltip.is_empty() {
        resp = resp.on_hover_text(tooltip);
    }
    resp
}

/// Circular icon button (e.g., paper-plane Send action or floating scroll-to-bottom button).
#[allow(clippy::too_many_arguments)]
pub fn circle_icon_button(
    ui: &mut Ui,
    icon: IconKind,
    diameter: f32,
    icon_size: f32,
    fill: Color32,
    hover_fill: Color32,
    icon_color: Color32,
    enabled: bool,
    tooltip: &str,
) -> Response {
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, mut resp) = ui.allocate_exact_size(vec2(diameter, diameter), sense);

    let effective_fill = if !enabled {
        fill.linear_multiply(0.45)
    } else if resp.hovered() {
        hover_fill
    } else {
        fill
    };
    let effective_icon = if enabled {
        icon_color
    } else {
        icon_color.linear_multiply(0.65)
    };

    ui.painter()
        .circle_filled(rect.center(), diameter * 0.5, effective_fill);

    let icon_rect = Rect::from_center_size(rect.center(), vec2(icon_size, icon_size));
    paint_icon(ui.painter(), icon_rect, icon, effective_icon, 1.6);

    if enabled {
        resp = resp.on_hover_cursor(CursorIcon::PointingHand);
    }
    if !tooltip.is_empty() {
        resp = resp.on_hover_text(tooltip);
    }
    resp
}

/// Render a circular avatar image (without stealing clicks from parent rows) or a deterministic
/// monogram badge when no local image is cached.
pub fn render_avatar(ui: &mut Ui, path: Option<&Path>, mid: &str, name: &str, size: f32) {
    let (rect, _) = ui.allocate_exact_size(vec2(size, size), Sense::hover());
    if !crate::ui::is_rect_near_viewport(rect, ui.clip_rect(), 160.0) {
        return;
    }
    if let Some(p) = path.filter(|p| crate::media::is_non_empty_file(p)) {
        let radius = (size * 0.5).round().clamp(1.0, 255.0) as u8;
        Image::new(file_uri(p))
            .fit_to_exact_size(vec2(size, size))
            .corner_radius(CornerRadius::same(radius))
            .paint_at(ui, rect);
    } else {
        ui.painter()
            .circle_filled(rect.center(), size * 0.5, avatar_color(mid));
        ui.painter().text(
            rect.center(),
            Align2::CENTER_CENTER,
            initial_char(name),
            FontId::proportional((size * 0.44).max(11.0)),
            Color32::WHITE,
        );
    }
}

/// Format an unread counter label, capping display values above 99 to `"99+"`.
pub fn format_unread_badge_label(count: u32) -> String {
    if count > 99 {
        "99+".to_string()
    } else {
        count.to_string()
    }
}

/// Compute the pixel width for an unread badge of `height`:
/// single-digit counts produce a square (`width == height`, rendered as a true circle),
/// while multi-digit counts expand cleanly into a full-radius pill.
pub fn compute_unread_badge_width(label: &str, text_width: f32, height: f32) -> f32 {
    if label.len() <= 1 {
        height.max((text_width + 4.0).ceil())
    } else {
        (text_width + (height * 0.6).max(9.0)).ceil().max(height)
    }
}

/// Paint an unread notification badge into `rect` as a true circle (when roughly square)
/// or a full-radius capsule pill, with `galley` centered inside.
pub fn paint_unread_badge_rect(
    painter: &Painter,
    rect: Rect,
    galley: Arc<Galley>,
    bg: Color32,
    fg: Color32,
) {
    if rect.width() <= rect.height() + 0.5 {
        painter.circle_filled(rect.center(), rect.height() * 0.5, bg);
    } else {
        let radius = (rect.height() * 0.5).ceil().clamp(1.0, 255.0) as u8;
        painter.rect_filled(rect, CornerRadius::same(radius), bg);
    }
    let text_pos = pos2(
        rect.center().x - galley.size().x * 0.5,
        rect.center().y - galley.size().y * 0.5,
    );
    painter.galley(text_pos, galley, fg);
}

/// Allocate and paint an unread count badge that never stretches vertically inside tall rows
/// and never steals clicks from parent tabs or chat list items.
pub fn render_unread_badge(
    ui: &mut Ui,
    count: u32,
    height: f32,
    font_size: f32,
    bg: Color32,
    fg: Color32,
) -> Rect {
    let label = format_unread_badge_label(count);
    let galley = ui
        .painter()
        .layout_no_wrap(label.clone(), FontId::proportional(font_size), fg);
    let width = compute_unread_badge_width(&label, galley.size().x, height);
    let (rect, _) = ui.allocate_exact_size(vec2(width, height), Sense::hover());
    paint_unread_badge_rect(ui.painter(), rect, galley, bg, fg);
    rect
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unread_badge_label_caps_at_99_plus() {
        assert_eq!(format_unread_badge_label(1), "1");
        assert_eq!(format_unread_badge_label(9), "9");
        assert_eq!(format_unread_badge_label(99), "99");
        assert_eq!(format_unread_badge_label(100), "99+");
    }

    #[test]
    fn unread_badge_width_is_circle_for_single_digit_and_pill_for_multi_digit() {
        assert_eq!(compute_unread_badge_width("3", 6.0, 18.0), 18.0);
        assert!(compute_unread_badge_width("12", 12.0, 18.0) > 18.0);
        assert!(compute_unread_badge_width("99+", 18.0, 18.0) > 18.0);
    }

    #[test]
    fn render_unread_badge_stays_circular_and_vertically_centered_in_tall_row() {
        let ctx = egui::Context::default();
        let mut row_rect = Rect::NOTHING;
        let mut single_rect = Rect::NOTHING;
        let mut overflow_rect = Rect::NOTHING;

        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                row_rect = ui
                    .horizontal_centered(|ui| {
                        ui.set_min_height(37.0);
                        single_rect =
                            render_unread_badge(ui, 3, 18.0, 10.0, Color32::RED, Color32::WHITE);
                        overflow_rect =
                            render_unread_badge(ui, 150, 18.0, 10.0, Color32::RED, Color32::WHITE);
                    })
                    .response
                    .rect;
            });
        });

        assert!((single_rect.width() - 18.0).abs() < 0.01);
        assert!((single_rect.height() - 18.0).abs() < 0.01);
        assert!(row_rect.height() >= 37.0 - 0.01);
        assert!((single_rect.center().y - row_rect.center().y).abs() <= 1.0);

        assert!(overflow_rect.width() > 18.0);
        assert!((overflow_rect.height() - 18.0).abs() < 0.01);
    }
}
