use std::path::Path;

use egui::{
    pos2, vec2, Align, Color32, Context, CornerRadius, FontId, Frame, Layout, Margin, Rect,
    SidePanel, Stroke,
};

use crate::ui::chat_list::ChatFilterTab;
use crate::ui::icons::{self, IconKind};
use crate::ui::theme::LinePalette;

/// User actions emitted from the leftmost desktop Navigation Rail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NavRailAction {
    SelectFilter(ChatFilterTab),
    OpenQuickSwitcher,
    ToggleTheme,
    ToggleSidebar,
    OpenSettings,
}

/// Render the slim vertical desktop Navigation Rail on the far left of the workspace.
#[allow(clippy::too_many_arguments)]
pub fn render_nav_rail(
    ctx: &Context,
    display_name: &str,
    my_mid: &str,
    my_avatar_path: Option<&Path>,
    is_mock: bool,
    active_tab: ChatFilterTab,
    total_unread: u32,
    dark_mode: bool,
    settings_open: bool,
    sidebar_visible: bool,
    compact: bool,
    palette: &LinePalette,
) -> Option<NavRailAction> {
    let rail_width = if compact { 56.0 } else { 64.0 };
    let btn_box = if compact { 38.0 } else { 42.0 };
    let icon_size = if compact { 19.0 } else { 20.0 };
    let mut action: Option<NavRailAction> = None;

    SidePanel::left("nav_rail_panel")
        .exact_width(rail_width)
        .resizable(false)
        .frame(
            Frame::new()
                .fill(palette.rail_bg)
                .inner_margin(Margin::symmetric(0, 12)),
        )
        .show(ctx, |ui| {
            // Paint a clean 1px right border along the rail edge.
            let panel_rect = ui.max_rect().expand2(vec2(0.0, 12.0));
            ui.painter().line_segment(
                [panel_rect.right_top(), panel_rect.right_bottom()],
                Stroke::new(1.0_f32, palette.border),
            );

            ui.vertical_centered(|ui| {
                // 1. Top user profile avatar + green live dot
                let avatar_size = 38.0;
                let avatar_top_left = pos2(
                    ui.cursor().center().x - avatar_size * 0.5,
                    ui.cursor().top(),
                );
                let avatar_rect =
                    Rect::from_min_size(avatar_top_left, vec2(avatar_size, avatar_size));

                icons::render_avatar(ui, my_avatar_path, my_mid, display_name, avatar_size);

                // Live presence indicator dot (#10B981) with subtle rail_bg ring
                let dot_center = pos2(avatar_rect.right() - 4.0, avatar_rect.bottom() - 4.0);
                ui.painter()
                    .circle_filled(dot_center, 6.0, palette.rail_bg);
                ui.painter()
                    .circle_filled(dot_center, 4.3, palette.success);

                let tooltip = if is_mock {
                    format!("{display_name} [MOCK]")
                } else {
                    display_name.to_string()
                };
                ui.interact(
                    avatar_rect,
                    ui.id().with("nav_rail_profile_avatar"),
                    egui::Sense::hover(),
                )
                .on_hover_text(tooltip);

                ui.add_space(16.0);

                // Subtle separator below profile avatar
                let sep_w = rail_width * 0.45;
                let (sep_rect, _) = ui.allocate_exact_size(vec2(sep_w, 1.0), egui::Sense::hover());
                ui.painter()
                    .rect_filled(sep_rect, CornerRadius::ZERO, palette.border);

                ui.add_space(14.0);

                // 2. Middle navigation items (all backed by real features)
                let chat_active = matches!(active_tab, ChatFilterTab::All | ChatFilterTab::Unread);
                let chat_resp = icons::icon_button(
                    ui,
                    IconKind::Chat,
                    btn_box,
                    icon_size,
                    "แชททั้งหมด",
                    chat_active,
                    palette,
                );
                if total_unread > 0 {
                    paint_unread_badge(ui, chat_resp.rect, total_unread, palette);
                }
                if chat_resp.clicked() {
                    action = Some(NavRailAction::SelectFilter(ChatFilterTab::All));
                }

                ui.add_space(6.0);

                if icons::icon_button(
                    ui,
                    IconKind::Friends,
                    btn_box,
                    icon_size,
                    "แชทส่วนตัว / เพื่อน",
                    active_tab == ChatFilterTab::Direct,
                    palette,
                )
                .clicked()
                {
                    action = Some(NavRailAction::SelectFilter(ChatFilterTab::Direct));
                }

                ui.add_space(6.0);

                if icons::icon_button(
                    ui,
                    IconKind::Groups,
                    btn_box,
                    icon_size,
                    "กลุ่มและห้องแชท",
                    active_tab == ChatFilterTab::Groups,
                    palette,
                )
                .clicked()
                {
                    action = Some(NavRailAction::SelectFilter(ChatFilterTab::Groups));
                }

                ui.add_space(6.0);

                if icons::icon_button(
                    ui,
                    IconKind::Search,
                    btn_box,
                    icon_size,
                    "สลับห้องแชทเร็ว (Ctrl+K)",
                    false,
                    palette,
                )
                .clicked()
                {
                    action = Some(NavRailAction::OpenQuickSwitcher);
                }
            });

            // 3. Bottom-pinned utility controls
            ui.with_layout(Layout::bottom_up(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.y = 6.0;

                if icons::icon_button(
                    ui,
                    IconKind::Settings,
                    btn_box,
                    icon_size,
                    "ตั้งค่า",
                    settings_open,
                    palette,
                )
                .clicked()
                {
                    action = Some(NavRailAction::OpenSettings);
                }

                if icons::icon_button(
                    ui,
                    IconKind::SidebarToggle,
                    btn_box,
                    icon_size,
                    "ซ่อน/แสดงรายชื่อแชท",
                    !sidebar_visible,
                    palette,
                )
                .clicked()
                {
                    action = Some(NavRailAction::ToggleSidebar);
                }

                let theme_icon = if dark_mode {
                    IconKind::Sun
                } else {
                    IconKind::Moon
                };
                if icons::icon_button(
                    ui,
                    theme_icon,
                    btn_box,
                    icon_size,
                    "สลับโหมดสว่าง/มืด",
                    false,
                    palette,
                )
                .clicked()
                {
                    action = Some(NavRailAction::ToggleTheme);
                }
            });
        });

    action
}

fn paint_unread_badge(ui: &egui::Ui, btn_rect: Rect, total_unread: u32, palette: &LinePalette) {
    let label = icons::format_unread_badge_label(total_unread);
    let galley = ui.painter().layout_no_wrap(
        label.clone(),
        FontId::proportional(10.0),
        Color32::WHITE,
    );
    let badge_h = 16.0;
    let badge_w = icons::compute_unread_badge_width(&label, galley.size().x, badge_h);
    let badge_center = pos2(btn_rect.right() - 5.0, btn_rect.top() + 6.0);
    let badge_rect = Rect::from_center_size(badge_center, vec2(badge_w, badge_h));

    if badge_w <= badge_h + 0.5 {
        ui.painter()
            .circle_filled(badge_center, badge_h * 0.5 + 1.2, palette.rail_bg);
    } else {
        ui.painter().rect_filled(
            badge_rect.expand(1.2),
            CornerRadius::same(9),
            palette.rail_bg,
        );
    }
    icons::paint_unread_badge_rect(
        ui.painter(),
        badge_rect,
        galley,
        palette.notification,
        Color32::WHITE,
    );
}
