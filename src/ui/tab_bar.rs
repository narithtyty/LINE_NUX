use std::collections::HashSet;

use egui::scroll_area::ScrollBarVisibility;
use egui::{
    epaint::RectShape, pos2, vec2, Color32, Context, CornerRadius, CursorIcon, FontId, Frame, Id,
    Key, Label, LayerId, Margin, Order, PointerButton, Rect, Response, RichText, ScrollArea, Sense,
    Shape, Stroke, StrokeKind, TopBottomPanel, Ui, UiBuilder,
};
use serde::{Deserialize, Serialize};

use crate::domain::ChatSummary;
use crate::ui::icons::{self, IconKind};
use crate::ui::theme::LinePalette;

/// A single open chat tab in the browser-style tab strip.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatTab {
    pub chat_mid: String,
    #[serde(default)]
    pub pinned: bool,
}

/// Serializable snapshot of open chat tabs persisted in SQLite `app_meta`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PersistedTabs {
    pub tabs: Vec<ChatTab>,
    pub active_chat_mid: Option<String>,
}

/// Pure in-memory manager for browser-style multi-chat tabs.
#[derive(Debug, Default, Clone)]
pub struct TabManager {
    tabs: Vec<ChatTab>,
    active_chat_mid: Option<String>,
}

impl TabManager {
    pub fn tabs(&self) -> &[ChatTab] {
        &self.tabs
    }

    pub fn active_chat_mid(&self) -> Option<&str> {
        self.active_chat_mid.as_deref()
    }

    pub fn is_empty(&self) -> bool {
        self.tabs.is_empty()
    }

    pub fn is_pinned(&self, chat_mid: &str) -> bool {
        self.tabs
            .iter()
            .any(|t| t.chat_mid == chat_mid && t.pinned)
    }

    pub fn clear(&mut self) {
        self.tabs.clear();
        self.active_chat_mid = None;
    }

    /// Clear active tab focus without closing open tabs.
    pub fn clear_active(&mut self) -> bool {
        self.active_chat_mid.take().is_some()
    }

    /// Open a new tab for `chat_mid` or focus an existing tab.
    ///
    /// Returns `true` if the tab list or active tab changed.
    pub fn open_or_focus(&mut self, chat_mid: String) -> bool {
        if chat_mid.trim().is_empty() {
            return false;
        }
        let exists = self.tabs.iter().any(|t| t.chat_mid == chat_mid);
        if exists {
            if self.active_chat_mid.as_deref() == Some(chat_mid.as_str()) {
                return false;
            }
            self.active_chat_mid = Some(chat_mid);
            true
        } else {
            self.tabs.push(ChatTab {
                chat_mid: chat_mid.clone(),
                pinned: false,
            });
            self.active_chat_mid = Some(chat_mid);
            true
        }
    }

    /// Remove `chat_mid` if present. If it was active, selects the tab at the same index
    /// (the right neighbor), or else the last tab, or `None`.
    pub fn close_tab(&mut self, chat_mid: &str) -> (bool, Option<String>) {
        let Some(pos) = self.tabs.iter().position(|t| t.chat_mid == chat_mid) else {
            return (false, self.active_chat_mid.clone());
        };
        self.tabs.remove(pos);

        if self.active_chat_mid.as_deref() == Some(chat_mid) {
            self.active_chat_mid = self
                .tabs
                .get(pos)
                .or_else(|| self.tabs.last())
                .map(|t| t.chat_mid.clone());
        }

        (true, self.active_chat_mid.clone())
    }

    /// Toggle pin status of `chat_mid` and stably partition pinned tabs before unpinned tabs.
    pub fn toggle_pin(&mut self, chat_mid: &str) -> bool {
        let Some(tab) = self.tabs.iter_mut().find(|t| t.chat_mid == chat_mid) else {
            return false;
        };
        tab.pinned = !tab.pinned;
        self.tabs.sort_by_key(|t| !t.pinned);
        true
    }

    /// Reorder `chat_mid` to `target_index`, strictly staying within its own zone
    /// (pinned tabs reorder only among pinned tabs; unpinned tabs reorder only among unpinned tabs).
    ///
    /// Preserves `active_chat_mid`. Returns `true` if the tab order actually changed.
    pub fn move_tab(&mut self, chat_mid: &str, target_index: usize) -> bool {
        let Some(from_idx) = self.tabs.iter().position(|t| t.chat_mid == chat_mid) else {
            return false;
        };
        let pinned_count = self.tabs.iter().filter(|t| t.pinned).count();
        let (zone_start, zone_end) = if self.tabs[from_idx].pinned {
            (0, pinned_count)
        } else {
            (pinned_count, self.tabs.len())
        };
        if zone_end <= zone_start + 1 {
            return false;
        }
        let clamped_target = target_index.clamp(zone_start, zone_end - 1);
        if clamped_target == from_idx {
            return false;
        }
        let tab = self.tabs.remove(from_idx);
        self.tabs.insert(clamped_target, tab);
        true
    }

    /// Close all tabs except pinned tabs and `keep_mid`.
    pub fn close_other_tabs(&mut self, keep_mid: &str) -> (bool, Option<String>) {
        let prev_len = self.tabs.len();
        let prev_active = self.active_chat_mid.clone();

        self.tabs.retain(|t| t.pinned || t.chat_mid == keep_mid);

        let active_valid = self
            .active_chat_mid
            .as_deref()
            .is_some_and(|mid| self.tabs.iter().any(|t| t.chat_mid == mid));
        if !active_valid {
            if self.tabs.iter().any(|t| t.chat_mid == keep_mid) {
                self.active_chat_mid = Some(keep_mid.to_string());
            } else {
                self.active_chat_mid = self.tabs.last().map(|t| t.chat_mid.clone());
            }
        }

        let changed = self.tabs.len() != prev_len || self.active_chat_mid != prev_active;
        (changed, self.active_chat_mid.clone())
    }

    /// Close all unpinned tabs, preserving pinned tabs.
    pub fn close_all_unpinned(&mut self) -> (bool, Option<String>) {
        let prev_len = self.tabs.len();
        let prev_active = self.active_chat_mid.clone();

        self.tabs.retain(|t| t.pinned);

        let active_valid = self
            .active_chat_mid
            .as_deref()
            .is_some_and(|mid| self.tabs.iter().any(|t| t.chat_mid == mid));
        if !active_valid {
            self.active_chat_mid = self.tabs.last().map(|t| t.chat_mid.clone());
        }

        let changed = self.tabs.len() != prev_len || self.active_chat_mid != prev_active;
        (changed, self.active_chat_mid.clone())
    }

    /// Cycle the active tab by `delta` with wrap-around.
    pub fn cycle_active(&mut self, delta: isize) -> Option<String> {
        if self.tabs.is_empty() {
            return None;
        }
        let len = self.tabs.len();
        let next_idx = match self
            .active_chat_mid
            .as_deref()
            .and_then(|mid| self.tabs.iter().position(|t| t.chat_mid == mid))
        {
            Some(pos) => (pos as isize + delta).rem_euclid(len as isize) as usize,
            None => {
                if delta < 0 {
                    len - 1
                } else {
                    0
                }
            }
        };
        let next_mid = self.tabs[next_idx].chat_mid.clone();
        self.active_chat_mid = Some(next_mid.clone());
        Some(next_mid)
    }

    /// Serialize open tabs and active tab into JSON for SQLite persistence.
    pub fn to_json(&self) -> String {
        let payload = PersistedTabs {
            tabs: self.tabs.clone(),
            active_chat_mid: self.active_chat_mid.clone(),
        };
        serde_json::to_string(&payload).unwrap_or_else(|_| "{}".to_string())
    }

    /// Restore open tabs from persisted JSON, sanitizing duplicates, empty IDs,
    /// pin ordering, and invalid active tab pointers.
    pub fn from_json(raw: &str) -> Self {
        let Ok(parsed) = serde_json::from_str::<PersistedTabs>(raw) else {
            return Self::default();
        };

        let mut seen = HashSet::new();
        let mut tabs = Vec::with_capacity(parsed.tabs.len());
        for tab in parsed.tabs {
            let trimmed = tab.chat_mid.trim();
            if trimmed.is_empty() {
                continue;
            }
            if seen.insert(trimmed.to_string()) {
                tabs.push(ChatTab {
                    chat_mid: trimmed.to_string(),
                    pinned: tab.pinned,
                });
            }
        }

        tabs.sort_by_key(|t| !t.pinned);

        let active_chat_mid = parsed
            .active_chat_mid
            .filter(|mid| tabs.iter().any(|t| t.chat_mid == *mid))
            .or_else(|| tabs.first().map(|t| t.chat_mid.clone()));

        Self {
            tabs,
            active_chat_mid,
        }
    }
}

/// User interaction emitted by [`render_tab_bar`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TabBarAction {
    Activate(String),
    Close(String),
    TogglePin(String),
    CloseOthers(String),
    CloseAllUnpinned,
    Reorder {
        chat_mid: String,
        target_index: usize,
    },
}

const TAB_DRAG_STATE_ID_KEY: &str = "chat_tab_bar_drag_state";
const TAB_DRAG_START_THRESHOLD: f32 = 6.0;

#[derive(Debug, Clone, Default)]
struct TabDragState {
    chat_mid: String,
    pinned: bool,
    press_origin_x: f32,
    grab_offset_x: f32,
    active: bool,
}

#[derive(Debug, Clone)]
struct TabLayoutInfo {
    index: usize,
    chat_mid: String,
    pinned: bool,
    title: String,
    rect: Rect,
}

fn drag_state_id() -> Id {
    Id::new(TAB_DRAG_STATE_ID_KEY)
}

/// Cancel any active tab drag gesture. Returns `true` if an active drag was cancelled.
pub fn cancel_active_drag(ctx: &Context) -> bool {
    let state = ctx.data(|d| d.get_temp::<TabDragState>(drag_state_id()));
    if state.is_some_and(|s| s.active) {
        ctx.data_mut(|d| d.remove_temp::<TabDragState>(drag_state_id()));
        true
    } else {
        false
    }
}

/// Given rendered tab layouts, the dragged tab's `chat_mid` & `pinned` status, and current `pointer_x`,
/// compute `Some((target_index, indicator_x))` if dropping here would move the tab to a new index
/// within its same pinned/unpinned zone, or `None` if it is a no-op or invalid.
fn compute_drop_target(
    layouts: &[TabLayoutInfo],
    drag_chat_mid: &str,
    drag_pinned: bool,
    pointer_x: f32,
) -> Option<(usize, f32)> {
    let from_idx = layouts
        .iter()
        .find(|t| t.chat_mid == drag_chat_mid)
        .map(|t| t.index)?;
    let zone_tabs: Vec<&TabLayoutInfo> =
        layouts.iter().filter(|t| t.pinned == drag_pinned).collect();
    if zone_tabs.len() <= 1 {
        return None;
    }

    let zone_start = zone_tabs.first()?.index;
    let zone_end = zone_start + zone_tabs.len();

    let mut insert_slot = zone_end;
    for tab in &zone_tabs {
        if pointer_x < tab.rect.center().x {
            insert_slot = tab.index;
            break;
        }
    }

    let target_index = if insert_slot > from_idx {
        insert_slot - 1
    } else {
        insert_slot
    };
    if target_index == from_idx {
        return None;
    }

    let indicator_x = if insert_slot == zone_start {
        zone_tabs.first()?.rect.min.x - 2.0
    } else if insert_slot == zone_end {
        zone_tabs.last()?.rect.max.x + 2.0
    } else {
        (layouts[insert_slot - 1].rect.max.x + layouts[insert_slot].rect.min.x) * 0.5
    };

    Some((target_index, indicator_x))
}

struct RenderedTabOutcome {
    action: Option<TabBarAction>,
    started_drag: Option<TabDragState>,
    layout: TabLayoutInfo,
}

/// Render the browser-style multi-chat tab bar at the top of the central chat panel.
pub fn render_tab_bar(
    ui: &mut Ui,
    tab_manager: &TabManager,
    chats: &[ChatSummary],
    palette: &LinePalette,
) -> Option<TabBarAction> {
    if tab_manager.is_empty() {
        ui.ctx()
            .data_mut(|d| d.remove_temp::<TabDragState>(drag_state_id()));
        return None;
    }

    let mut drag_state: Option<TabDragState> = ui.ctx().data(|d| d.get_temp(drag_state_id()));
    if let Some(ref d) = drag_state {
        let valid = tab_manager
            .tabs()
            .iter()
            .any(|t| t.chat_mid == d.chat_mid && t.pinned == d.pinned);
        if !valid {
            drag_state = None;
            ui.ctx()
                .data_mut(|data| data.remove_temp::<TabDragState>(drag_state_id()));
        }
    }

    let pinned_count = tab_manager.tabs().iter().filter(|t| t.pinned).count();
    let unpinned_count = tab_manager.tabs().len().saturating_sub(pinned_count);
    let is_dragging_any = drag_state.as_ref().is_some_and(|d| d.active);
    let active_drag_mid = drag_state
        .as_ref()
        .filter(|d| d.active)
        .map(|d| d.chat_mid.clone());

    let mut action: Option<TabBarAction> = None;
    let mut layouts: Vec<TabLayoutInfo> = Vec::with_capacity(tab_manager.tabs().len());

    TopBottomPanel::top("chat_tab_bar")
        .exact_height(38.0)
        .frame(
            Frame::new()
                .fill(palette.sidebar_bg)
                .inner_margin(Margin::symmetric(8, 0)),
        )
        .show_inside(ui, |ui| {
            let panel_rect = ui.max_rect();

            ScrollArea::horizontal()
                .id_salt("chat_tab_bar_scroll")
                .drag_to_scroll(false)
                .scroll_bar_visibility(ScrollBarVisibility::VisibleWhenNeeded)
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        ui.set_min_height(37.0);

                        for (index, tab) in tab_manager.tabs().iter().enumerate() {
                            let zone_count = if tab.pinned {
                                pinned_count
                            } else {
                                unpinned_count
                            };
                            let can_drag = zone_count > 1;
                            let is_being_dragged =
                                active_drag_mid.as_deref() == Some(tab.chat_mid.as_str());

                            let outcome = render_single_tab(
                                ui,
                                index,
                                tab,
                                tab_manager.active_chat_mid(),
                                chats,
                                palette,
                                can_drag,
                                drag_state.is_some(),
                                is_being_dragged,
                                is_dragging_any,
                            );
                            layouts.push(outcome.layout);
                            if let Some(tab_act) = outcome.action {
                                action = Some(tab_act);
                            }
                            if drag_state.is_none() {
                                if let Some(started) = outcome.started_drag {
                                    drag_state = Some(started);
                                }
                            }
                        }
                    });
                });

            ui.painter().hline(
                panel_rect.x_range(),
                panel_rect.max.y - 0.5,
                Stroke::new(1.0_f32, palette.border),
            );

            let primary_down = ui.input(|i| i.pointer.primary_down());
            let pointer_pos =
                ui.input(|i| i.pointer.interact_pos().or_else(|| i.pointer.latest_pos()));
            let esc_pressed = ui.input(|i| i.key_pressed(Key::Escape));

            if let Some(mut drag) = drag_state {
                if esc_pressed {
                    ui.ctx()
                        .data_mut(|d| d.remove_temp::<TabDragState>(drag_state_id()));
                    if drag.active {
                        action = None;
                    }
                } else if primary_down {
                    if !drag.active {
                        if let Some(pos) = pointer_pos {
                            if (pos.x - drag.press_origin_x).abs() >= TAB_DRAG_START_THRESHOLD {
                                drag.active = true;
                            }
                        }
                    }

                    if drag.active {
                        action = None;
                        ui.ctx().set_cursor_icon(CursorIcon::Grabbing);

                        if let Some(pos) = pointer_pos {
                            if let Some((_, raw_indicator_x)) =
                                compute_drop_target(&layouts, &drag.chat_mid, drag.pinned, pos.x)
                            {
                                let min_ind_x = panel_rect.min.x + 2.0;
                                let max_ind_x = (panel_rect.max.x - 2.0).max(min_ind_x);
                                let indicator_x = raw_indicator_x.clamp(min_ind_x, max_ind_x);
                                let indicator_painter = ui.ctx().layer_painter(LayerId::new(
                                    Order::Foreground,
                                    Id::new("chat_tab_drop_indicator"),
                                ));
                                let top_pt = pos2(indicator_x, panel_rect.min.y + 4.0);
                                let bot_pt = pos2(indicator_x, panel_rect.max.y - 4.0);
                                indicator_painter.line_segment(
                                    [top_pt, bot_pt],
                                    Stroke::new(2.5_f32, palette.accent),
                                );
                                indicator_painter.circle_filled(top_pt, 3.0, palette.accent);
                                indicator_painter.circle_filled(bot_pt, 3.0, palette.accent);
                            }

                            if let Some(dragged_layout) =
                                layouts.iter().find(|t| t.chat_mid == drag.chat_mid)
                            {
                                let ghost_w = dragged_layout.rect.width().clamp(96.0, 220.0);
                                let ghost_h = 30.0;
                                let min_x = panel_rect.min.x - 24.0;
                                let max_x = (panel_rect.max.x - ghost_w + 24.0).max(min_x);
                                let ghost_x = (pos.x - drag.grab_offset_x).clamp(min_x, max_x);
                                let ghost_y = panel_rect.center().y - ghost_h * 0.5;
                                let ghost_rect = Rect::from_min_size(
                                    pos2(ghost_x, ghost_y),
                                    vec2(ghost_w, ghost_h),
                                );

                                let ghost_painter = ui.ctx().layer_painter(LayerId::new(
                                    Order::Tooltip,
                                    Id::new("chat_tab_drag_ghost"),
                                ));
                                ghost_painter.rect(
                                    ghost_rect,
                                    CornerRadius::same(8),
                                    palette.surface_bg.gamma_multiply(0.95),
                                    Stroke::new(1.5_f32, palette.accent),
                                    StrokeKind::Inside,
                                );

                                let mut text_min_x = ghost_rect.min.x + 10.0;
                                if drag.pinned {
                                    let pin_rect = Rect::from_center_size(
                                        pos2(text_min_x + 5.5, ghost_rect.center().y),
                                        vec2(11.0, 11.0),
                                    );
                                    icons::paint_icon(
                                        &ghost_painter,
                                        pin_rect,
                                        IconKind::Pin,
                                        palette.accent,
                                        1.4,
                                    );
                                    text_min_x += 17.0;
                                }

                                let text_rect = Rect::from_min_max(
                                    pos2(text_min_x, ghost_rect.min.y + 2.0),
                                    pos2(
                                        (ghost_rect.max.x - 10.0).max(text_min_x),
                                        ghost_rect.max.y - 2.0,
                                    ),
                                );
                                let text_painter = ghost_painter.with_clip_rect(text_rect);
                                let galley = text_painter.layout_no_wrap(
                                    dragged_layout.title.clone(),
                                    FontId::proportional(12.5),
                                    palette.primary_text,
                                );
                                let text_pos = pos2(
                                    text_rect.min.x,
                                    text_rect.center().y - galley.size().y * 0.5,
                                );
                                text_painter.galley(text_pos, galley, palette.primary_text);
                            }
                        }
                    }

                    ui.ctx()
                        .data_mut(|d| d.insert_temp(drag_state_id(), drag));
                } else {
                    ui.ctx()
                        .data_mut(|d| d.remove_temp::<TabDragState>(drag_state_id()));
                    if drag.active {
                        action = None;
                        if let Some(pos) = pointer_pos {
                            if let Some((target_index, _)) =
                                compute_drop_target(&layouts, &drag.chat_mid, drag.pinned, pos.x)
                            {
                                action = Some(TabBarAction::Reorder {
                                    chat_mid: drag.chat_mid,
                                    target_index,
                                });
                            }
                        }
                    }
                }
            }
        });

    action
}

#[allow(clippy::too_many_arguments)]
fn render_single_tab(
    ui: &mut Ui,
    index: usize,
    tab: &ChatTab,
    active_chat_mid: Option<&str>,
    chats: &[ChatSummary],
    palette: &LinePalette,
    can_drag: bool,
    has_drag_state: bool,
    is_being_dragged: bool,
    is_dragging_any: bool,
) -> RenderedTabOutcome {
    let chat = chats.iter().find(|c| c.chat_mid == tab.chat_mid);
    let title = chat
        .map(|c| c.name.as_str())
        .filter(|name| !name.is_empty())
        .unwrap_or(tab.chat_mid.as_str());
    let unread_count = chat.map(|c| c.unread_count).unwrap_or(0);
    let is_active = active_chat_mid == Some(tab.chat_mid.as_str());

    let bg_idx = ui.painter().add(Shape::Noop);
    let mut body_resp_opt: Option<Response> = None;
    let mut close_resp_opt: Option<Response> = None;

    let outer_resp = ui
        .horizontal_centered(|ui| {
            ui.spacing_mut().item_spacing.x = 0.0;
            ui.set_min_height(37.0);

            let body_resp = ui
                .scope_builder(
                    UiBuilder::new()
                        .id_salt(("chat_tab_body", &tab.chat_mid))
                        .sense(Sense::click_and_drag()),
                    |ui| {
                        ui.horizontal_centered(|ui| {
                            ui.set_min_height(37.0);
                            ui.spacing_mut().item_spacing.x = 6.0;
                            ui.add_space(10.0);

                            icons::render_avatar(
                                ui,
                                chat.and_then(|c| c.avatar_local_path.as_deref()),
                                &tab.chat_mid,
                                title,
                                20.0,
                            );

                            if tab.pinned {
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

                            ui.scope(|ui| {
                                ui.set_max_width(146.0);
                                let mut text = RichText::new(title).size(13.0).color(if is_active {
                                    palette.primary_text
                                } else {
                                    palette.muted_text
                                });
                                if is_active {
                                    text = text.strong();
                                }
                                ui.add(Label::new(text).truncate().selectable(false));
                            });

                            if !is_active && unread_count > 0 {
                                icons::render_unread_badge(
                                    ui,
                                    unread_count,
                                    18.0,
                                    10.0,
                                    palette.unread_badge_bg,
                                    palette.unread_badge_text,
                                );
                            }

                            ui.add_space(if tab.pinned { 10.0 } else { 4.0 });
                        });
                    },
                )
                .response;
            body_resp_opt = Some(body_resp);

            if !tab.pinned {
                let (close_rect, c_resp) =
                    ui.allocate_exact_size(vec2(18.0, 18.0), Sense::click());
                let c_resp = if is_dragging_any {
                    c_resp
                } else {
                    c_resp.on_hover_cursor(CursorIcon::PointingHand)
                };
                if !is_dragging_any && c_resp.hovered() {
                    ui.painter().rect_filled(
                        close_rect,
                        CornerRadius::same(5),
                        palette.surface_subtle,
                    );
                }
                let x_rect = Rect::from_center_size(close_rect.center(), vec2(10.0, 10.0));
                icons::paint_icon(
                    ui.painter(),
                    x_rect,
                    IconKind::Close,
                    if !is_dragging_any && c_resp.hovered() {
                        palette.primary_text
                    } else {
                        palette.muted_text
                    },
                    1.5,
                );
                ui.add_space(6.0);
                close_resp_opt = Some(c_resp);
            }
        })
        .response;

    let tab_rect = outer_resp.rect;
    let body_hovered = body_resp_opt.as_ref().is_some_and(Response::hovered);
    let close_hovered = close_resp_opt.as_ref().is_some_and(Response::hovered);
    let tab_hovered = body_hovered || close_hovered;

    let tab_rounding = CornerRadius {
        nw: 8,
        ne: 8,
        sw: 0,
        se: 0,
    };

    if is_being_dragged {
        ui.painter().set(
            bg_idx,
            Shape::Rect(RectShape::new(
                tab_rect,
                tab_rounding,
                palette.surface_subtle,
                Stroke::new(1.0_f32, palette.border),
                StrokeKind::Inside,
            )),
        );
    } else {
        let bg_fill = if is_active {
            palette.surface_bg
        } else if !is_dragging_any && tab_hovered {
            palette.hover_chat_bg
        } else {
            Color32::TRANSPARENT
        };

        ui.painter()
            .set(bg_idx, Shape::rect_filled(tab_rect, tab_rounding, bg_fill));

        if is_active {
            let bar_rect = Rect::from_min_max(
                pos2(tab_rect.min.x, tab_rect.max.y - 2.5),
                tab_rect.max,
            );
            ui.painter()
                .rect_filled(bar_rect, CornerRadius::ZERO, palette.accent);
        }
    }

    let mut action: Option<TabBarAction> = None;
    let mut started_drag: Option<TabDragState> = None;

    if let Some(body_resp) = body_resp_opt {
        let body_resp = if is_dragging_any {
            body_resp
        } else {
            let body_resp = body_resp.on_hover_cursor(CursorIcon::PointingHand);
            if tab.pinned {
                body_resp.on_hover_text("ปักหมุดไว้ (คลิกขวาเพื่อจัดการ)")
            } else {
                body_resp
            }
        };

        if !is_dragging_any {
            if can_drag && !has_drag_state && body_resp.drag_started_by(PointerButton::Primary) {
                let press_x = ui
                    .input(|i| i.pointer.press_origin().or_else(|| i.pointer.interact_pos()))
                    .map(|p| p.x)
                    .unwrap_or(tab_rect.center().x);
                started_drag = Some(TabDragState {
                    chat_mid: tab.chat_mid.clone(),
                    pinned: tab.pinned,
                    press_origin_x: press_x,
                    grab_offset_x: (press_x - tab_rect.min.x).clamp(0.0, tab_rect.width()),
                    active: false,
                });
            }

            let close_clicked = close_resp_opt.as_ref().is_some_and(Response::clicked);
            let middle_clicked = body_resp.middle_clicked()
                || close_resp_opt.as_ref().is_some_and(Response::middle_clicked);

            if close_clicked || (!tab.pinned && middle_clicked) {
                action = Some(TabBarAction::Close(tab.chat_mid.clone()));
            } else if body_resp.clicked() {
                action = Some(TabBarAction::Activate(tab.chat_mid.clone()));
            }

            let chat_mid = tab.chat_mid.clone();
            let pinned = tab.pinned;
            body_resp.context_menu(|ui| {
                render_tab_context_menu(ui, &chat_mid, pinned, &mut action);
            });
        }
    }

    if !is_dragging_any {
        if let Some(close_resp) = close_resp_opt {
            let chat_mid = tab.chat_mid.clone();
            let pinned = tab.pinned;
            close_resp.context_menu(|ui| {
                render_tab_context_menu(ui, &chat_mid, pinned, &mut action);
            });
        }
    }

    RenderedTabOutcome {
        action,
        started_drag,
        layout: TabLayoutInfo {
            index,
            chat_mid: tab.chat_mid.clone(),
            pinned: tab.pinned,
            title: title.to_string(),
            rect: tab_rect,
        },
    }
}

fn render_tab_context_menu(
    ui: &mut Ui,
    chat_mid: &str,
    pinned: bool,
    action: &mut Option<TabBarAction>,
) {
    let pin_label = if pinned {
        "เลิกปักหมุดแท็บ"
    } else {
        "ปักหมุดแท็บ"
    };
    if ui.button(pin_label).clicked() {
        *action = Some(TabBarAction::TogglePin(chat_mid.to_string()));
        ui.close_menu();
    }
    if ui.button("ปิดแท็บนี้").clicked() {
        *action = Some(TabBarAction::Close(chat_mid.to_string()));
        ui.close_menu();
    }
    if ui.button("ปิดแท็บอื่น").clicked() {
        *action = Some(TabBarAction::CloseOthers(chat_mid.to_string()));
        ui.close_menu();
    }
    if ui.button("ปิดแท็บที่ไม่ปักหมุดทั้งหมด").clicked() {
        *action = Some(TabBarAction::CloseAllUnpinned);
        ui.close_menu();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_focus_close_selects_neighbor_tab() {
        let mut mgr = TabManager::default();
        assert!(mgr.is_empty());

        assert!(mgr.open_or_focus("u1".to_string()));
        assert!(mgr.open_or_focus("u2".to_string()));
        assert!(mgr.open_or_focus("u3".to_string()));
        assert_eq!(mgr.tabs().len(), 3);
        assert_eq!(mgr.active_chat_mid(), Some("u3"));

        // Focusing an already-active tab reports no change.
        assert!(!mgr.open_or_focus("u3".to_string()));

        // Focusing middle tab changes active without duplicating.
        assert!(mgr.open_or_focus("u2".to_string()));
        assert_eq!(mgr.tabs().len(), 3);
        assert_eq!(mgr.active_chat_mid(), Some("u2"));

        // Closing active middle tab selects right neighbor (same index -> u3).
        let (changed, next) = mgr.close_tab("u2");
        assert!(changed);
        assert_eq!(next.as_deref(), Some("u3"));
        assert_eq!(mgr.active_chat_mid(), Some("u3"));

        // Closing last active tab selects new last tab (u1).
        let (changed, next) = mgr.close_tab("u3");
        assert!(changed);
        assert_eq!(next.as_deref(), Some("u1"));

        // Closing final tab leaves None.
        let (changed, next) = mgr.close_tab("u1");
        assert!(changed);
        assert_eq!(next, None);
        assert!(mgr.is_empty());

        // Closing non-existent tab is a no-op.
        let (changed, next) = mgr.close_tab("unknown");
        assert!(!changed);
        assert_eq!(next, None);
    }

    #[test]
    fn pin_keeps_pinned_tabs_left_and_protects_from_bulk_close() {
        let mut mgr = TabManager::default();
        mgr.open_or_focus("a".to_string());
        mgr.open_or_focus("b".to_string());
        mgr.open_or_focus("c".to_string());
        mgr.open_or_focus("d".to_string());

        // Pin "c", then pin "b" -> pinned tabs should be stably ordered before unpinned.
        assert!(mgr.toggle_pin("c"));
        let mids: Vec<&str> = mgr.tabs().iter().map(|t| t.chat_mid.as_str()).collect();
        assert_eq!(mids, vec!["c", "a", "b", "d"]);
        assert!(mgr.is_pinned("c"));

        assert!(mgr.toggle_pin("b"));
        let mids: Vec<&str> = mgr.tabs().iter().map(|t| t.chat_mid.as_str()).collect();
        assert_eq!(mids, vec!["c", "b", "a", "d"]);

        // close_other_tabs("a") retains pinned tabs ("c", "b") and "a".
        let (changed, next) = mgr.close_other_tabs("a");
        assert!(changed);
        let mids: Vec<&str> = mgr.tabs().iter().map(|t| t.chat_mid.as_str()).collect();
        assert_eq!(mids, vec!["c", "b", "a"]);
        assert_eq!(next.as_deref(), Some("a"));

        // close_all_unpinned retains only pinned tabs ("c", "b") and falls back to last pinned.
        let (changed, next) = mgr.close_all_unpinned();
        assert!(changed);
        let mids: Vec<&str> = mgr.tabs().iter().map(|t| t.chat_mid.as_str()).collect();
        assert_eq!(mids, vec!["c", "b"]);
        assert_eq!(next.as_deref(), Some("b"));
    }

    #[test]
    fn cycle_active_wraps_around_and_json_roundtrips() {
        let mut mgr = TabManager::default();
        assert_eq!(mgr.cycle_active(1), None);

        mgr.open_or_focus("t1".to_string());
        mgr.open_or_focus("t2".to_string());
        mgr.open_or_focus("t3".to_string());
        mgr.toggle_pin("t2"); // Order: ["t2", "t1", "t3"], active: "t3"

        assert_eq!(mgr.cycle_active(1).as_deref(), Some("t2"));
        assert_eq!(mgr.cycle_active(-1).as_deref(), Some("t3"));
        assert_eq!(mgr.cycle_active(-1).as_deref(), Some("t1"));

        let json = mgr.to_json();
        let restored = TabManager::from_json(&json);
        assert_eq!(restored.tabs(), mgr.tabs());
        assert_eq!(restored.active_chat_mid(), Some("t1"));

        // Sanitization: drops empty IDs, deduplicates, sorts pinned first, fixes invalid active.
        let dirty = r#"{
            "tabs": [
                {"chat_mid": "", "pinned": false},
                {"chat_mid": "x", "pinned": false},
                {"chat_mid": "y", "pinned": true},
                {"chat_mid": "x", "pinned": true}
            ],
            "active_chat_mid": "missing"
        }"#;
        let cleaned = TabManager::from_json(dirty);
        let mids: Vec<&str> = cleaned.tabs().iter().map(|t| t.chat_mid.as_str()).collect();
        assert_eq!(mids, vec!["y", "x"]);
        assert!(cleaned.is_pinned("y"));
        assert!(!cleaned.is_pinned("x"));
        assert_eq!(cleaned.active_chat_mid(), Some("y"));
    }

    #[test]
    fn render_tab_bar_with_inactive_unread_badge_renders_cleanly() {
        let mut mgr = TabManager::default();
        mgr.open_or_focus("inactive_chat".to_string());
        mgr.open_or_focus("active_chat".to_string());
        assert_eq!(mgr.active_chat_mid(), Some("active_chat"));

        let chats = vec![
            ChatSummary {
                chat_mid: "inactive_chat".to_string(),
                name: "Alice".to_string(),
                chat_type: crate::domain::ChatType::User,
                avatar_url: None,
                avatar_local_path: None,
                last_message_preview: "Hi".to_string(),
                last_message_at: 1_700_000_000,
                unread_count: 3,
                is_e2ee_enabled: false,
                is_muted: false,
                is_favorite: false,
            },
            ChatSummary {
                chat_mid: "active_chat".to_string(),
                name: "Bob".to_string(),
                chat_type: crate::domain::ChatType::User,
                avatar_url: None,
                avatar_local_path: None,
                last_message_preview: "Hello".to_string(),
                last_message_at: 1_700_000_100,
                unread_count: 0,
                is_e2ee_enabled: true,
                is_muted: false,
                is_favorite: false,
            },
        ];

        let palette = LinePalette::for_theme(false);
        let ctx = egui::Context::default();
        let mut action = None;

        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                action = render_tab_bar(ui, &mgr, &chats, &palette);
            });
        });

        assert_eq!(action, None);
        assert_eq!(mgr.tabs().len(), 2);
        assert_eq!(mgr.active_chat_mid(), Some("active_chat"));
    }

    #[test]
    fn move_tab_reorders_within_pinned_and_unpinned_zones_strictly() {
        let mut mgr = TabManager::default();
        mgr.open_or_focus("p1".to_string());
        mgr.open_or_focus("p2".to_string());
        mgr.toggle_pin("p1");
        mgr.toggle_pin("p2");

        mgr.open_or_focus("u1".to_string());
        mgr.open_or_focus("u2".to_string());
        mgr.open_or_focus("u3".to_string());
        mgr.open_or_focus("u2".to_string());
        assert_eq!(mgr.active_chat_mid(), Some("u2"));

        // Reorder u1 to index 4 -> ["p1", "p2", "u2", "u3", "u1"].
        assert!(mgr.move_tab("u1", 4));
        let mids: Vec<&str> = mgr.tabs().iter().map(|t| t.chat_mid.as_str()).collect();
        assert_eq!(mids, vec!["p1", "p2", "u2", "u3", "u1"]);
        assert_eq!(mgr.active_chat_mid(), Some("u2"));

        // Reorder u1 back to index 2 -> ["p1", "p2", "u1", "u2", "u3"].
        assert!(mgr.move_tab("u1", 2));
        let mids: Vec<&str> = mgr.tabs().iter().map(|t| t.chat_mid.as_str()).collect();
        assert_eq!(mids, vec!["p1", "p2", "u1", "u2", "u3"]);

        // Attempt to move u1 into pinned zone (target 0) -> clamped to 2 (no-op).
        assert!(!mgr.move_tab("u1", 0));
        let mids: Vec<&str> = mgr.tabs().iter().map(|t| t.chat_mid.as_str()).collect();
        assert_eq!(mids, vec!["p1", "p2", "u1", "u2", "u3"]);

        // Attempt to move u3 into pinned zone (target 0) -> clamped to 2, stays unpinned.
        assert!(mgr.move_tab("u3", 0));
        let mids: Vec<&str> = mgr.tabs().iter().map(|t| t.chat_mid.as_str()).collect();
        assert_eq!(mids, vec!["p1", "p2", "u3", "u1", "u2"]);
        assert!(!mgr.is_pinned("u3"));

        // Reorder pinned p1 to index 1 -> ["p2", "p1", ...].
        assert!(mgr.move_tab("p1", 1));
        let mids: Vec<&str> = mgr.tabs().iter().map(|t| t.chat_mid.as_str()).collect();
        assert_eq!(mids, vec!["p2", "p1", "u3", "u1", "u2"]);

        // Attempt to move pinned p2 into unpinned zone (target 4) -> clamped to 1, stays pinned.
        assert!(mgr.move_tab("p2", 4));
        let mids: Vec<&str> = mgr.tabs().iter().map(|t| t.chat_mid.as_str()).collect();
        assert_eq!(mids, vec!["p1", "p2", "u3", "u1", "u2"]);
        assert!(mgr.is_pinned("p2"));

        // Unknown chat_mid -> false.
        assert!(!mgr.move_tab("missing", 0));

        // Single tab in zone -> false.
        let mut single_mgr = TabManager::default();
        single_mgr.open_or_focus("only_p".to_string());
        single_mgr.toggle_pin("only_p");
        single_mgr.open_or_focus("only_u".to_string());
        assert!(!single_mgr.move_tab("only_p", 1));
        assert!(!single_mgr.move_tab("only_u", 0));

        // JSON roundtrip preserves reordered pinned & unpinned orders.
        let json = mgr.to_json();
        let restored = TabManager::from_json(&json);
        assert_eq!(restored.tabs(), mgr.tabs());
        assert_eq!(restored.active_chat_mid(), Some("u2"));
    }

    #[test]
    fn compute_drop_target_respects_zone_boundaries_and_skips_noops() {
        let layouts = vec![
            TabLayoutInfo {
                index: 0,
                chat_mid: "p1".to_string(),
                pinned: true,
                title: "P1".to_string(),
                rect: Rect::from_min_max(pos2(10.0, 0.0), pos2(90.0, 37.0)),
            },
            TabLayoutInfo {
                index: 1,
                chat_mid: "p2".to_string(),
                pinned: true,
                title: "P2".to_string(),
                rect: Rect::from_min_max(pos2(94.0, 0.0), pos2(174.0, 37.0)),
            },
            TabLayoutInfo {
                index: 2,
                chat_mid: "u1".to_string(),
                pinned: false,
                title: "U1".to_string(),
                rect: Rect::from_min_max(pos2(178.0, 0.0), pos2(278.0, 37.0)),
            },
            TabLayoutInfo {
                index: 3,
                chat_mid: "u2".to_string(),
                pinned: false,
                title: "U2".to_string(),
                rect: Rect::from_min_max(pos2(282.0, 0.0), pos2(382.0, 37.0)),
            },
            TabLayoutInfo {
                index: 4,
                chat_mid: "u3".to_string(),
                pinned: false,
                title: "U3".to_string(),
                rect: Rect::from_min_max(pos2(386.0, 0.0), pos2(486.0, 37.0)),
            },
        ];

        // Dragging u1 (idx 2):
        assert_eq!(compute_drop_target(&layouts, "u1", false, 190.0), None);
        assert_eq!(compute_drop_target(&layouts, "u1", false, 260.0), None);
        // Right half of u2 (center = 332.0):
        let res = compute_drop_target(&layouts, "u1", false, 350.0);
        assert_eq!(res, Some((3, (382.0 + 386.0) * 0.5)));
        // Past right of u3:
        let res = compute_drop_target(&layouts, "u1", false, 520.0);
        assert_eq!(res, Some((4, 486.0 + 2.0)));
        // Over pinned tab p1 -> clamped to zone_start=2 (no-op for u1):
        assert_eq!(compute_drop_target(&layouts, "u1", false, 40.0), None);

        // Dragging u3 (idx 4):
        // Over pinned tab p1 -> clamped to start of unpinned zone (2):
        let res = compute_drop_target(&layouts, "u3", false, 40.0);
        assert_eq!(res, Some((2, 178.0 - 2.0)));
        // Over left half of u2:
        let res = compute_drop_target(&layouts, "u3", false, 300.0);
        assert_eq!(res, Some((3, (278.0 + 282.0) * 0.5)));

        // Dragging p1 (idx 0):
        // Over unpinned tab u3 -> clamped to end of pinned zone (1):
        let res = compute_drop_target(&layouts, "p1", true, 450.0);
        assert_eq!(res, Some((1, 174.0 + 2.0)));
    }

    #[test]
    fn render_tab_bar_mouse_drag_and_drop_emits_reorder_action() {
        let mut mgr = TabManager::default();
        mgr.open_or_focus("a".to_string());
        mgr.open_or_focus("b".to_string());
        mgr.open_or_focus("c".to_string());

        let chats = vec![
            ChatSummary {
                chat_mid: "a".to_string(),
                name: "Alpha".to_string(),
                chat_type: crate::domain::ChatType::User,
                avatar_url: None,
                avatar_local_path: None,
                last_message_preview: String::new(),
                last_message_at: 0,
                unread_count: 0,
                is_e2ee_enabled: false,
                is_muted: false,
                is_favorite: false,
            },
            ChatSummary {
                chat_mid: "b".to_string(),
                name: "Beta".to_string(),
                chat_type: crate::domain::ChatType::User,
                avatar_url: None,
                avatar_local_path: None,
                last_message_preview: String::new(),
                last_message_at: 0,
                unread_count: 0,
                is_e2ee_enabled: false,
                is_muted: false,
                is_favorite: false,
            },
            ChatSummary {
                chat_mid: "c".to_string(),
                name: "Gamma".to_string(),
                chat_type: crate::domain::ChatType::User,
                avatar_url: None,
                avatar_local_path: None,
                last_message_preview: String::new(),
                last_message_at: 0,
                unread_count: 0,
                is_e2ee_enabled: false,
                is_muted: false,
                is_favorite: false,
            },
        ];

        let palette = LinePalette::for_theme(false);
        let screen_rect = Rect::from_min_size(pos2(0.0, 0.0), vec2(800.0, 200.0));

        // 1. Test full mouse drag-and-drop reorder from tab 'a' to right of tab 'c'.
        let ctx = egui::Context::default();
        let run_drag_frame = |events: Vec<egui::Event>| -> Option<TabBarAction> {
            let mut action = None;
            let raw_input = egui::RawInput {
                screen_rect: Some(screen_rect),
                events,
                ..Default::default()
            };
            let _ = ctx.run(raw_input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    action = render_tab_bar(ui, &mgr, &chats, &palette);
                });
            });
            action
        };

        // Frame 1: lay out tab rects.
        assert_eq!(run_drag_frame(Vec::new()), None);

        // Start inside tab 'a' and drop past the right edge of tab 'c'.
        let start_pos = pos2(55.0, 19.0);
        let drop_pos = pos2(520.0, 19.0);

        // Frame 2: primary press on tab 'a'.
        assert_eq!(
            run_drag_frame(vec![
                egui::Event::PointerMoved(start_pos),
                egui::Event::PointerButton {
                    pos: start_pos,
                    button: PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ]),
            None
        );

        // Frame 3: move pointer past threshold to the right of tab 'c' while primary held.
        assert_eq!(
            run_drag_frame(vec![egui::Event::PointerMoved(drop_pos)]),
            None
        );

        // Frame 4: release primary button -> emits Reorder { chat_mid: "a", target_index: 2 }.
        let release_action = run_drag_frame(vec![
            egui::Event::PointerMoved(drop_pos),
            egui::Event::PointerButton {
                pos: drop_pos,
                button: PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            },
        ]);
        assert_eq!(
            release_action,
            Some(TabBarAction::Reorder {
                chat_mid: "a".to_string(),
                target_index: 2,
            })
        );

        // 2. Test normal short click (press & release without moving past threshold) emits Activate.
        let click_ctx = egui::Context::default();
        let run_click_frame = |events: Vec<egui::Event>| -> Option<TabBarAction> {
            let mut action = None;
            let raw_input = egui::RawInput {
                screen_rect: Some(screen_rect),
                events,
                ..Default::default()
            };
            let _ = click_ctx.run(raw_input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    action = render_tab_bar(ui, &mgr, &chats, &palette);
                });
            });
            action
        };

        assert_eq!(run_click_frame(Vec::new()), None);
        let click_pos = pos2(55.0, 19.0);
        assert_eq!(
            run_click_frame(vec![
                egui::Event::PointerMoved(click_pos),
                egui::Event::PointerButton {
                    pos: click_pos,
                    button: PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ]),
            None
        );
        let click_action = run_click_frame(vec![egui::Event::PointerButton {
            pos: click_pos,
            button: PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        }]);
        assert_eq!(click_action, Some(TabBarAction::Activate("a".to_string())));
    }
}
