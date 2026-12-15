use std::collections::HashSet;

use egui::scroll_area::ScrollBarVisibility;
use egui::{
    pos2, vec2, Color32, CornerRadius, CursorIcon, Frame, Label, Margin, Rect, Response, RichText,
    ScrollArea, Sense, Shape, Stroke, TopBottomPanel, Ui, UiBuilder,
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
}

/// Render the browser-style multi-chat tab bar at the top of the central chat panel.
pub fn render_tab_bar(
    ui: &mut Ui,
    tab_manager: &TabManager,
    chats: &[ChatSummary],
    palette: &LinePalette,
) -> Option<TabBarAction> {
    if tab_manager.is_empty() {
        return None;
    }

    let mut action: Option<TabBarAction> = None;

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
                .scroll_bar_visibility(ScrollBarVisibility::VisibleWhenNeeded)
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        ui.set_min_height(37.0);

                        for tab in tab_manager.tabs() {
                            if let Some(tab_act) = render_single_tab(
                                ui,
                                tab,
                                tab_manager.active_chat_mid(),
                                chats,
                                palette,
                            ) {
                                action = Some(tab_act);
                            }
                        }
                    });
                });

            ui.painter().hline(
                panel_rect.x_range(),
                panel_rect.max.y - 0.5,
                Stroke::new(1.0_f32, palette.border),
            );
        });

    action
}

fn render_single_tab(
    ui: &mut Ui,
    tab: &ChatTab,
    active_chat_mid: Option<&str>,
    chats: &[ChatSummary],
    palette: &LinePalette,
) -> Option<TabBarAction> {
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
                        .sense(Sense::click()),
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
                let c_resp = c_resp.on_hover_cursor(CursorIcon::PointingHand);
                if c_resp.hovered() {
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
                    if c_resp.hovered() {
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

    let bg_fill = if is_active {
        palette.surface_bg
    } else if tab_hovered {
        palette.hover_chat_bg
    } else {
        Color32::TRANSPARENT
    };

    ui.painter().set(
        bg_idx,
        Shape::rect_filled(
            tab_rect,
            CornerRadius {
                nw: 8,
                ne: 8,
                sw: 0,
                se: 0,
            },
            bg_fill,
        ),
    );

    if is_active {
        let bar_rect = Rect::from_min_max(
            pos2(tab_rect.min.x, tab_rect.max.y - 2.5),
            tab_rect.max,
        );
        ui.painter()
            .rect_filled(bar_rect, CornerRadius::ZERO, palette.accent);
    }

    let mut action: Option<TabBarAction> = None;

    if let Some(body_resp) = body_resp_opt {
        let body_resp = body_resp.on_hover_cursor(CursorIcon::PointingHand);
        let body_resp = if tab.pinned {
            body_resp.on_hover_text("ปักหมุดไว้ (คลิกขวาเพื่อจัดการ)")
        } else {
            body_resp
        };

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

    if let Some(close_resp) = close_resp_opt {
        let chat_mid = tab.chat_mid.clone();
        let pinned = tab.pinned;
        close_resp.context_menu(|ui| {
            render_tab_context_menu(ui, &chat_mid, pinned, &mut action);
        });
    }

    action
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
}
