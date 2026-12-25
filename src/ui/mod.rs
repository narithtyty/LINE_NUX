mod automation;
pub mod chat_list;
pub mod chat_view;
pub mod emoji;
pub mod flex_view;
pub mod fonts;
pub mod icons;
pub mod login_view;
mod management;
pub mod nav_rail;
mod organizer;
mod privacy;
pub mod quick_switcher;
pub mod settings;
pub mod sticker_picker;
pub mod tab_bar;
pub mod theme;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use chrono::{Local, TimeZone};
use egui::{
    Align, Align2, Area, Button, CentralPanel, CornerRadius, CursorIcon, Frame, Id, Key, Layout,
    Margin, Modifiers, Order, RichText, SidePanel, Stroke, TopBottomPanel,
};

use crate::bridge::BridgeHandle;
use crate::config::AppPaths;
use crate::domain::{
    default_sticker_packs, AuthState, BackendEvent, ChatAnnouncement, ChatMessage, ChatSummary,
    ConnectionState, MessageContent, PendingText, ReadReceipt, SearchHit, StickerPack, UiCommand,
};
use crate::ui::chat_list::ChatFilterTab;
use crate::ui::chat_view::{ChatViewAction, ChatViewState, ImagePreviewState, StagedAttachment};
use crate::ui::emoji::ColorEmojiCache;
use crate::ui::login_view::QrTextureState;
use crate::ui::nav_rail::NavRailAction;
use crate::ui::quick_switcher::QuickSwitcherState;
use crate::ui::settings::{SettingsModalState, UiSettings};
use crate::ui::tab_bar::{TabBarAction, TabManager};
use crate::ui::theme::{
    apply_theme_with_options, detect_system_dark_mode, AccentPreset, FontScale, LinePalette,
    ThemeMode,
};

const INFO_TOAST_DURATION: Duration = Duration::from_secs(4);
const ERROR_TOAST_DURATION: Duration = Duration::from_secs(5);

/// Visual severity of an ephemeral toast notification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToastKind {
    Info,
    Error,
}

/// Responsive desktop workspace layout breakpoint tiers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LayoutMode {
    Large,   // >= 1100px: full Nav Rail (64px) + resizable Chat List (260..=450) + Conversation
    Medium,  // 860..1100px: compact Nav Rail (56px) + Chat List (260..=320) + Conversation
    Compact, // < 860px: auto-hide Nav Rail; show Chat List OR Conversation with Back button
}

/// Map current window width in logical points to a responsive [`LayoutMode`].
pub(crate) fn compute_layout_mode(screen_width: f32) -> LayoutMode {
    if screen_width >= 1100.0 {
        LayoutMode::Large
    } else if screen_width >= 860.0 {
        LayoutMode::Medium
    } else {
        LayoutMode::Compact
    }
}

/// Format the native desktop window title with a total unread count badge prefix.
pub fn format_window_title(is_mock: bool, total_unread: u32) -> String {
    let base = if is_mock {
        "LINE_NUX (Mock Demo)"
    } else {
        "LINE_NUX"
    };
    if total_unread == 0 {
        base.to_string()
    } else if total_unread > 99 {
        format!("(99+) {base}")
    } else {
        format!("({total_unread}) {base}")
    }
}

/// Vertical preload buffer (in logical pixels) outside the scroll viewport where images
/// start decoding/fetching before entering the visible region.
pub(crate) const LAZY_IMAGE_PRELOAD_MARGIN_PX: f32 = 280.0;

/// Return `true` when `rect` intersects `clip_rect` expanded vertically by `margin` px.
/// If `clip_rect` is non-positive/uninitialized (e.g., headless layout probes), returns `true`.
pub(crate) fn is_rect_near_viewport(rect: egui::Rect, clip_rect: egui::Rect, margin: f32) -> bool {
    if !clip_rect.is_positive() {
        return true;
    }
    rect.intersects(clip_rect.expand2(egui::vec2(0.0, margin.max(0.0))))
}

/// Convert a local filesystem path into a properly percent-encoded `file://` URI accepted by
/// `egui_extras` image loaders.
pub(crate) fn file_uri(path: &Path) -> String {
    url::Url::from_file_path(path)
        .or_else(|()| {
            let abs = std::env::current_dir()
                .map(|cwd| cwd.join(path))
                .unwrap_or_else(|_| path.to_path_buf());
            url::Url::from_file_path(abs)
        })
        .map(|u| u.to_string())
        .unwrap_or_else(|_| format!("file://{}", path.display()))
}

/// Format a millisecond UNIX timestamp as `HH:MM` if it falls on `today` in local time,
/// else `DD/MM`. Passing `today` lets list renderers resolve the current date once per frame.
pub(crate) fn format_timestamp_short_with_today(ms: i64, today: chrono::NaiveDate) -> String {
    if ms <= 0 {
        return String::new();
    }
    let Some(dt) = Local.timestamp_millis_opt(ms).single() else {
        return String::new();
    };
    if dt.date_naive() == today {
        dt.format("%H:%M").to_string()
    } else {
        dt.format("%d/%m").to_string()
    }
}

/// Format a millisecond UNIX timestamp as `HH:MM` if today in local time, else `DD/MM`.
pub(crate) fn format_timestamp_short(ms: i64) -> String {
    format_timestamp_short_with_today(ms, Local::now().date_naive())
}

/// Format a millisecond UNIX timestamp as `HH:MM` in local time for chat bubbles.
pub(crate) fn format_time_hm(ms: i64) -> String {
    if ms <= 0 {
        return String::new();
    }
    Local
        .timestamp_millis_opt(ms)
        .single()
        .map(|dt| dt.format("%H:%M").to_string())
        .unwrap_or_default()
}

/// Normalize `Event::Ime(ImeEvent::Commit(..))` into `ImeEvent::Disabled` + `Event::Text(..)`
/// so Linux Wayland (`zwp_text_input_v3`) direct commits without preedit (e.g. Thai XKB/IBus)
/// are not dropped by egui 0.31's stale `ime_cursor_range` guard in `TextEdit`.
pub(crate) fn normalize_ime_commit_events(events: &mut Vec<egui::Event>) {
    if !events
        .iter()
        .any(|e| matches!(e, egui::Event::Ime(egui::ImeEvent::Commit(_))))
    {
        return;
    }

    let mut normalized = Vec::with_capacity(events.len() + 2);
    for event in events.drain(..) {
        match event {
            egui::Event::Ime(egui::ImeEvent::Commit(text)) => {
                normalized.push(egui::Event::Ime(egui::ImeEvent::Disabled));
                if !text.is_empty() && text != "\n" && text != "\r" {
                    normalized.push(egui::Event::Text(text));
                }
            }
            other => normalized.push(other),
        }
    }
    *events = normalized;
}

/// Pure UI state decoupled from `BridgeHandle` and GPU textures for straightforward testing.
pub(crate) struct UiState {
    organizer: organizer::Organizer,
    automation: automation::AutomationUi,
    manager: management::Manager,
    pub auth_state: AuthState,
    pub qr_url: Option<String>,
    pub chats: Vec<ChatSummary>,
    pub tab_manager: TabManager,
    pub messages_by_chat: HashMap<String, Vec<ChatMessage>>,
    pub read_receipts_by_chat: HashMap<String, Vec<ReadReceipt>>,
    pub announcements_by_chat: HashMap<String, Vec<ChatAnnouncement>>,
    pub connection_state: ConnectionState,
    pub sticker_packs: Vec<StickerPack>,
    pub selected_sticker_pack: usize,
    pub sticker_paths: HashMap<String, PathBuf>,
    pub prefetched_stickers: HashSet<String>,
    pub search_query: String,
    pub last_searched_query: String,
    pub search_results: Vec<SearchHit>,
    pub outbox: std::collections::BTreeMap<i64, PendingText>,
    pub contexts: HashMap<String, Vec<ChatMessage>>,
    pub drafts_by_chat: HashMap<String, String>,
    pub staged_attachments_by_chat: HashMap<String, Vec<StagedAttachment>>,
    pub scroll_to_bottom_frames: HashMap<String, u8>,
    pub sticker_picker_open_by_chat: HashSet<String>,
    pub chat_view_states: HashMap<String, ChatViewState>,
    pub preview_image: ImagePreviewState,
    pub toast: Option<(String, ToastKind, Instant)>,
}

impl Default for UiState {
    fn default() -> Self {
        Self {
            organizer: Default::default(),
            automation: Default::default(),
            manager: Default::default(),
            auth_state: AuthState::Initializing,
            qr_url: None,
            chats: Vec::new(),
            tab_manager: TabManager::default(),
            messages_by_chat: HashMap::new(),
            read_receipts_by_chat: HashMap::new(),
            announcements_by_chat: HashMap::new(),
            connection_state: ConnectionState::default(),
            sticker_packs: default_sticker_packs(),
            selected_sticker_pack: 0,
            sticker_paths: HashMap::new(),
            prefetched_stickers: HashSet::new(),
            search_query: String::new(),
            last_searched_query: String::new(),
            search_results: Vec::new(),
            outbox: Default::default(),
            contexts: HashMap::new(),
            drafts_by_chat: HashMap::new(),
            staged_attachments_by_chat: HashMap::new(),
            scroll_to_bottom_frames: HashMap::new(),
            sticker_picker_open_by_chat: HashSet::new(),
            chat_view_states: HashMap::new(),
            preview_image: ImagePreviewState::default(),
            toast: None,
        }
    }
}

impl UiState {
    pub fn active_chat_mid(&self) -> Option<&str> {
        self.tab_manager.active_chat_mid()
    }

    /// Apply a single [`BackendEvent`] to the in-memory UI state.
    pub(crate) fn apply_event(&mut self, event: BackendEvent) {
        match event {
            BackendEvent::AccountDatabase(_) => {}
            BackendEvent::AuthStateChanged(next_state) => {
                match &next_state {
                    AuthState::LoggedOut => {
                        *self = Self::default();
                    }
                    AuthState::LoggedIn { .. } => {
                        self.qr_url = None;
                    }
                    _ => {}
                }
                self.auth_state = next_state;
            }

            BackendEvent::QrChallengeUpdated { url, pin } => {
                if !url.is_empty() {
                    self.qr_url = Some(url);
                }
                if let Some(pin_code) = pin {
                    self.auth_state = AuthState::WaitingForPinVerification(pin_code);
                }
            }

            BackendEvent::ChatsLoaded(mut chats) => {
                // Preserve any already-hydrated avatar path if incoming snapshot lacks it.
                let existing_avatars: HashMap<String, PathBuf> = self
                    .chats
                    .iter()
                    .filter_map(|c| {
                        c.avatar_local_path
                            .as_ref()
                            .map(|p| (c.chat_mid.clone(), p.clone()))
                    })
                    .collect();

                for chat in &mut chats {
                    if chat.avatar_local_path.is_none() {
                        if let Some(cached) = existing_avatars.get(&chat.chat_mid) {
                            chat.avatar_local_path = Some(cached.clone());
                        }
                    }
                }
                self.chats = chats;
            }

            BackendEvent::ChatToolsLoaded(data) => self.organizer.data = data,
            BackendEvent::SavedMessagesLoaded(saved) => self.organizer.saved = saved,
            BackendEvent::DraftsLoaded(drafts) => {
                self.drafts_by_chat = drafts.into_iter().collect();
            }
            BackendEvent::DraftSaveFailed { chat_mid, text } => {
                let draft = self.drafts_by_chat.entry(chat_mid).or_default();
                if !draft.is_empty() {
                    draft.insert(0, '\n');
                }
                draft.insert_str(0, &text);
            }
            BackendEvent::OutboxUpdated(item) => {
                self.outbox.insert(item.id, item);
            }
            BackendEvent::OutboxRemoved(id) => {
                self.outbox.remove(&id);
            }
            BackendEvent::MessageContext {
                chat_mid,
                message_id,
                mut messages,
            } => {
                if self.active_chat_mid() != Some(&chat_mid) {
                    return;
                }
                for msg in &mut messages {
                    self.hydrate_known_sticker(msg);
                }
                self.scroll_to_bottom_frames.remove(&chat_mid);
                let view = self.chat_view_states.entry(chat_mid.clone()).or_default();
                view.jump_to_bottom_requested = false;
                view.jump_to_message_id = Some(message_id.clone());
                view.highlight_message = Some((message_id, Instant::now()));
                self.contexts.insert(chat_mid, messages);
            }
            BackendEvent::MessagesLoaded {
                chat_mid,
                mut messages,
                prepend,
            } => {
                for msg in &mut messages {
                    self.hydrate_known_sticker(msg);
                }

                let entry = self.messages_by_chat.entry(chat_mid).or_default();
                if prepend {
                    let existing_ids: HashSet<String> =
                        entry.iter().map(|m| m.id.clone()).collect();
                    let mut prefix: Vec<ChatMessage> = messages
                        .into_iter()
                        .filter(|m| !existing_ids.contains(&m.id))
                        .collect();
                    prefix.append(entry);
                    *entry = prefix;
                } else {
                    // Preserve any already-hydrated local_paths, video previews, replies, unsent flags, and reactions.
                    let existing_paths: HashMap<String, PathBuf> = entry
                        .iter()
                        .filter_map(|m| extract_local_path(&m.content).map(|p| (m.id.clone(), p)))
                        .collect();
                    let existing_vprevs: HashMap<String, PathBuf> = entry
                        .iter()
                        .filter_map(|m| {
                            extract_video_preview_path(&m.content).map(|p| (m.id.clone(), p))
                        })
                        .collect();
                    let existing_meta: HashMap<
                        String,
                        (Option<String>, bool, Vec<crate::domain::MessageReaction>),
                    > = entry
                        .iter()
                        .map(|m| {
                            (
                                m.id.clone(),
                                (
                                    m.reply_to_message_id.clone(),
                                    m.is_unsent,
                                    m.reactions.clone(),
                                ),
                            )
                        })
                        .collect();

                    for msg in &mut messages {
                        if extract_local_path(&msg.content).is_none() {
                            if let Some(cached) = existing_paths.get(&msg.id) {
                                apply_local_path(&mut msg.content, cached.clone());
                            }
                        }
                        if extract_video_preview_path(&msg.content).is_none() {
                            if let Some(cached_prev) = existing_vprevs.get(&msg.id) {
                                apply_video_preview_path(&mut msg.content, cached_prev.clone());
                            }
                        }
                        if let Some((reply_id, was_unsent, reactions)) = existing_meta.get(&msg.id)
                        {
                            if msg.reply_to_message_id.is_none() {
                                msg.reply_to_message_id = reply_id.clone();
                            }
                            if *was_unsent {
                                msg.is_unsent = true;
                                msg.reactions.clear();
                            } else if msg.reactions.is_empty() && !reactions.is_empty() {
                                msg.reactions = reactions.clone();
                            }
                        }
                    }
                    *entry = messages;
                }
                entry.sort_by_key(|m| m.created_at);
            }

            BackendEvent::MessageReceived(mut msg) => {
                self.hydrate_known_sticker(&mut msg);
                let is_outgoing = msg.is_outgoing;
                let msg_chat_mid = msg.chat_mid.clone();
                let list = self
                    .messages_by_chat
                    .entry(msg.chat_mid.clone())
                    .or_default();

                let mut is_new_message = false;
                if let Some(existing) = list.iter_mut().find(|m| m.id == msg.id) {
                    if matches!(msg.content, MessageContent::Unsupported(_))
                        && !matches!(existing.content, MessageContent::Unsupported(_))
                    {
                        // Never allow an undecrypted echo to clobber an already-known message.
                    } else {
                        if extract_local_path(&msg.content).is_none() {
                            if let Some(cached) = extract_local_path(&existing.content) {
                                apply_local_path(&mut msg.content, cached);
                            }
                        }
                        if extract_video_preview_path(&msg.content).is_none() {
                            if let Some(cached_prev) = extract_video_preview_path(&existing.content)
                            {
                                apply_video_preview_path(&mut msg.content, cached_prev);
                            }
                        }
                        if let (
                            MessageContent::File {
                                file_name: old_name,
                                file_size: old_size,
                                ..
                            },
                            MessageContent::File {
                                file_name,
                                file_size,
                                ..
                            },
                        ) = (&existing.content, &mut msg.content)
                        {
                            if file_name.trim().is_empty() && !old_name.trim().is_empty() {
                                *file_name = old_name.clone();
                            }
                            if *file_size == 0 && *old_size > 0 {
                                *file_size = *old_size;
                            }
                        }
                        if msg.reply_to_message_id.is_none() {
                            msg.reply_to_message_id = existing.reply_to_message_id.clone();
                        }
                        if existing.is_unsent {
                            msg.is_unsent = true;
                            msg.reactions.clear();
                        } else if msg.reactions.is_empty() && !existing.reactions.is_empty() {
                            msg.reactions = existing.reactions.clone();
                        }
                        *existing = msg;
                    }
                } else {
                    is_new_message = true;
                    let needs_sort = list
                        .last()
                        .map(|last| last.created_at > msg.created_at)
                        .unwrap_or(false);
                    list.push(msg);
                    if needs_sort {
                        list.sort_by_key(|m| m.created_at);
                    }
                }

                if is_outgoing {
                    self.contexts.remove(&msg_chat_mid);
                    self.scroll_to_bottom_frames.insert(msg_chat_mid.clone(), 4);
                    if let Some(view_state) = self.chat_view_states.get_mut(&msg_chat_mid) {
                        view_state.on_message_received(true);
                    }
                } else if is_new_message && self.active_chat_mid() == Some(msg_chat_mid.as_str()) {
                    if let Some(view_state) = self.chat_view_states.get_mut(&msg_chat_mid) {
                        view_state.on_message_received(false);
                    }
                }
            }

            BackendEvent::AutomationLoaded(data) => self.automation.load(data),
            BackendEvent::AutomationSaved(result) => {
                if result.is_ok() {
                    self.toast = Some(("บันทึกแล้ว".into(), ToastKind::Info, Instant::now()));
                }
                self.automation.saved(result);
            }
            BackendEvent::RemindersDue(count) => {
                self.toast = Some((
                    format!("ถึงเวลาเตือน {count} รายการ"),
                    ToastKind::Info,
                    Instant::now(),
                ));
            }
            BackendEvent::BrowseResults {
                request,
                messages,
                error,
            } => self.manager.browser.receive(request, messages, error),
            BackendEvent::DownloadChanged { attachment, state } => {
                self.manager.progress(attachment, state)
            }
            BackendEvent::ForwardFinished { sent, failed } => {
                self.manager.forwarding = false;
                if failed.is_empty() {
                    self.toast = Some((
                        format!("ส่งต่อสำเร็จ {sent} รายการ"),
                        ToastKind::Info,
                        Instant::now(),
                    ));
                } else {
                    let names = self
                        .chats
                        .iter()
                        .filter(|c| failed.contains(&c.chat_mid))
                        .map(|c| c.name.as_str())
                        .collect::<Vec<_>>()
                        .join(", ");
                    self.toast = Some((
                        format!(
                            "ส่งต่อแล้ว {sent} รายการ ไม่สำเร็จ {} รายการใน {names}",
                            failed.len()
                        ),
                        ToastKind::Error,
                        Instant::now(),
                    ));
                }
            }
            BackendEvent::MediaReady { key, local_path } => {
                self.manager.browser.media(&key, &local_path);
                if let Some(mid) = key.strip_prefix("avatar:") {
                    for chat in &mut self.chats {
                        if chat.chat_mid == mid {
                            chat.avatar_local_path = Some(local_path.clone());
                        }
                    }
                } else if let Some(msg_id) = key.strip_prefix("img:") {
                    for messages in self
                        .messages_by_chat
                        .values_mut()
                        .chain(self.contexts.values_mut())
                    {
                        for msg in messages {
                            if let MessageContent::Image {
                                message_id,
                                local_path: slot,
                            } = &mut msg.content
                            {
                                if message_id == msg_id || msg.id == msg_id {
                                    *slot = Some(local_path.clone());
                                }
                            }
                        }
                    }
                    self.bump_scroll_if_newest_matches(msg_id);
                } else if let Some(msg_id) = key.strip_prefix("vprev:") {
                    for messages in self
                        .messages_by_chat
                        .values_mut()
                        .chain(self.contexts.values_mut())
                    {
                        for msg in messages {
                            if let MessageContent::Video {
                                message_id,
                                preview_local_path,
                                ..
                            } = &mut msg.content
                            {
                                if message_id == msg_id || msg.id == msg_id {
                                    *preview_local_path = Some(local_path.clone());
                                }
                            }
                        }
                    }
                } else if let Some(msg_id) = key.strip_prefix("media:") {
                    for messages in self
                        .messages_by_chat
                        .values_mut()
                        .chain(self.contexts.values_mut())
                    {
                        for msg in messages {
                            match &mut msg.content {
                                MessageContent::Video {
                                    message_id,
                                    local_path: slot,
                                    ..
                                }
                                | MessageContent::Audio {
                                    message_id,
                                    local_path: slot,
                                    ..
                                }
                                | MessageContent::File {
                                    message_id,
                                    local_path: slot,
                                    ..
                                } if message_id == msg_id || msg.id == msg_id => {
                                    *slot = Some(local_path.clone());
                                }
                                _ => {}
                            }
                        }
                    }
                    self.bump_scroll_if_newest_matches(msg_id);
                } else if let Some(sticker_id) = key.strip_prefix("sticker:") {
                    self.sticker_paths
                        .insert(sticker_id.to_string(), local_path.clone());
                    for messages in self
                        .messages_by_chat
                        .values_mut()
                        .chain(self.contexts.values_mut())
                    {
                        for msg in messages {
                            if let MessageContent::Sticker {
                                sticker_id: sid,
                                local_path: slot,
                                ..
                            } = &mut msg.content
                            {
                                if sid == sticker_id {
                                    *slot = Some(local_path.clone());
                                }
                            }
                        }
                    }
                }
            }

            BackendEvent::MediaCacheCleared { .. } => {
                for messages in self
                    .messages_by_chat
                    .values_mut()
                    .chain(self.contexts.values_mut())
                {
                    for msg in messages {
                        match &mut msg.content {
                            MessageContent::Image { local_path, .. }
                            | MessageContent::Sticker { local_path, .. }
                            | MessageContent::Audio { local_path, .. }
                            | MessageContent::File { local_path, .. } => {
                                *local_path = None;
                            }
                            MessageContent::Video {
                                preview_local_path,
                                local_path,
                                ..
                            } => {
                                *preview_local_path = None;
                                *local_path = None;
                            }
                            _ => {}
                        }
                    }
                }
                self.manager.browser.clear_media_paths();
                self.manager.jobs.retain(|(_, state)| match state {
                    crate::domain::DownloadState::Completed(p) => {
                        crate::media::is_non_empty_file(p)
                    }
                    _ => true,
                });
                for list in self.staged_attachments_by_chat.values_mut() {
                    list.retain(|att| crate::media::is_non_empty_file(att.path()));
                }
                self.staged_attachments_by_chat
                    .retain(|_, list| !list.is_empty());
                if self
                    .preview_image
                    .path
                    .as_ref()
                    .is_some_and(|p| !crate::media::is_non_empty_file(p))
                {
                    self.preview_image.close();
                }
                for chat in &mut self.chats {
                    chat.avatar_local_path = None;
                }
                self.sticker_paths.clear();
                self.prefetched_stickers.clear();
                for vs in self.chat_view_states.values_mut() {
                    vs.requested_media_keys.clear();
                }
            }

            BackendEvent::SearchResults(hits) => {
                self.search_results = hits;
            }

            BackendEvent::StickerPacksLoaded(packs) => {
                if !packs.is_empty() {
                    self.sticker_packs = packs;
                    if self.selected_sticker_pack >= self.sticker_packs.len() {
                        self.selected_sticker_pack = self.sticker_packs.len() - 1;
                    }
                }
            }

            BackendEvent::OpenTabsRestored { json } => {
                self.tab_manager = TabManager::from_json(&json);
            }

            BackendEvent::ScreenshotCaptured {
                chat_mid,
                file_path,
            } => {
                if chat_view::is_supported_image_path(&file_path) {
                    let staged = StagedAttachment::Image(file_path);
                    let list = self.staged_attachments_by_chat.entry(chat_mid).or_default();
                    if !list.contains(&staged) {
                        list.push(staged);
                    }
                    self.toast = Some((
                        "แคปหน้าจอแล้ว — กด Enter หรือคลิก \"ส่งไฟล์แนบ\" เพื่อส่ง".to_string(),
                        ToastKind::Info,
                        Instant::now(),
                    ));
                }
            }

            BackendEvent::ReadReceiptsUpdated { chat_mid, receipts } => {
                self.read_receipts_by_chat.insert(chat_mid, receipts);
            }

            BackendEvent::AnnouncementsLoaded {
                chat_mid,
                announcements,
            } => {
                self.announcements_by_chat.insert(chat_mid, announcements);
            }

            BackendEvent::MessageUnsent {
                chat_mid,
                message_id,
            } => {
                // Capture any cached local_path before clearing so we can close the preview lightbox if open on it.
                let mut unsent_paths: Vec<PathBuf> = Vec::new();
                for messages in self
                    .messages_by_chat
                    .values()
                    .chain(self.contexts.values())
                {
                    for msg in messages {
                        if msg.id == message_id {
                            if let Some(p) = extract_local_path(&msg.content) {
                                unsent_paths.push(p);
                            }
                        }
                    }
                }
                if self
                    .preview_image
                    .path
                    .as_ref()
                    .is_some_and(|open| unsent_paths.iter().any(|p| p == open))
                {
                    self.preview_image.close();
                }

                self.search_results
                    .retain(|hit| hit.message_id != message_id);
                for anns in self.announcements_by_chat.values_mut() {
                    anns.retain(|a| a.message_id.as_deref() != Some(message_id.as_str()));
                }
                self.automation.clear_reminder_for(&message_id);
                self.automation.data.jobs.retain(|job| {
                    job.kind != crate::domain::automation::JobKind::Reminder
                        || job.reference.as_ref() != Some(&message_id)
                });
                self.manager.browser.remove_unsent(&message_id);
                if let Some(f) = &mut self.manager.forward {
                    f.messages.retain(|m| m.id != message_id);
                }
                if let Some(vs) = self.chat_view_states.get_mut(&chat_mid) {
                    if let Some(ids) = vs.selection.as_mut() {
                        ids.remove(&message_id);
                    }
                    if vs.reply_target_id.as_deref() == Some(message_id.as_str()) {
                        vs.reply_target_id = None;
                    }
                    if vs.reaction_picker_msg_id.as_deref() == Some(message_id.as_str()) {
                        vs.reaction_picker_msg_id = None;
                    }
                    if vs.confirm_unsend_msg_id.as_deref() == Some(message_id.as_str()) {
                        vs.confirm_unsend_msg_id = None;
                    }
                    if vs.jump_to_message_id.as_deref() == Some(message_id.as_str()) {
                        vs.jump_to_message_id = None;
                    }
                }
                self.organizer
                    .saved
                    .retain(|hit| hit.message_id != message_id);

                if let Some(msg) = self
                    .contexts
                    .get_mut(&chat_mid)
                    .and_then(|messages| messages.iter_mut().find(|msg| msg.id == message_id))
                {
                    msg.is_unsent = true;
                    msg.reactions.clear();
                }
                if let Some(messages) = self.messages_by_chat.get_mut(&chat_mid) {
                    for msg in messages {
                        if msg.id == message_id {
                            msg.is_unsent = true;
                            msg.reactions.clear();
                        }
                    }
                } else {
                    for messages in self
                        .messages_by_chat
                        .values_mut()
                        .chain(self.contexts.values_mut())
                    {
                        for msg in messages {
                            if msg.id == message_id {
                                msg.is_unsent = true;
                                msg.reactions.clear();
                            }
                        }
                    }
                }
            }

            BackendEvent::MessageReactionsUpdated {
                chat_mid,
                message_id,
                reactions,
            } => {
                if let Some(msg) = self
                    .contexts
                    .get_mut(&chat_mid)
                    .and_then(|messages| messages.iter_mut().find(|msg| msg.id == message_id))
                {
                    msg.reactions = reactions.clone();
                }
                if let Some(messages) = self.messages_by_chat.get_mut(&chat_mid) {
                    for msg in messages {
                        if msg.id == message_id {
                            msg.reactions = reactions.clone();
                        }
                    }
                } else {
                    for messages in self
                        .messages_by_chat
                        .values_mut()
                        .chain(self.contexts.values_mut())
                    {
                        for msg in messages {
                            if msg.id == message_id {
                                msg.reactions = reactions.clone();
                            }
                        }
                    }
                }
            }

            BackendEvent::NotificationClicked { .. } => {
                // Handled directly by `LineNuxApp::drain_channels` to open the chat tab
                // and bring the window to the foreground.
            }

            BackendEvent::ConnectionStateChanged(state) => {
                self.connection_state = state;
            }

            BackendEvent::InfoToast(msg) => {
                self.toast = Some((msg, ToastKind::Info, Instant::now()));
            }

            BackendEvent::ErrorToast(msg) => {
                self.toast = Some((msg, ToastKind::Error, Instant::now()));
            }
        }
    }

    fn bump_scroll_if_newest_matches(&mut self, target_msg_id: &str) {
        let Some(active_mid) = self.active_chat_mid().map(str::to_string) else {
            return;
        };
        if self
            .chat_view_states
            .get(&active_mid)
            .is_some_and(|vs| vs.is_scrolled_up)
        {
            return;
        }
        let matches_newest = self
            .messages_by_chat
            .get(&active_mid)
            .and_then(|msgs| msgs.last())
            .is_some_and(|newest| {
                newest.id == target_msg_id
                    || match &newest.content {
                        MessageContent::Image { message_id, .. }
                        | MessageContent::Video { message_id, .. }
                        | MessageContent::Audio { message_id, .. }
                        | MessageContent::File { message_id, .. } => message_id == target_msg_id,
                        _ => false,
                    }
            });
        if matches_newest {
            let entry = self.scroll_to_bottom_frames.entry(active_mid).or_insert(0);
            *entry = (*entry).max(2);
        }
    }

    fn hydrate_known_sticker(&self, msg: &mut ChatMessage) {
        if let MessageContent::Sticker {
            sticker_id,
            local_path,
            ..
        } = &mut msg.content
        {
            if local_path.is_none() {
                if let Some(cached) = self.sticker_paths.get(sticker_id) {
                    *local_path = Some(cached.clone());
                }
            }
        }
    }
}

fn extract_local_path(content: &MessageContent) -> Option<PathBuf> {
    match content {
        MessageContent::Image { local_path, .. }
        | MessageContent::Sticker { local_path, .. }
        | MessageContent::Video { local_path, .. }
        | MessageContent::Audio { local_path, .. }
        | MessageContent::File { local_path, .. } => local_path.clone(),
        MessageContent::Text(_)
        | MessageContent::Location { .. }
        | MessageContent::Flex { .. }
        | MessageContent::Call { .. }
        | MessageContent::Contact { .. }
        | MessageContent::ChatEvent { .. }
        | MessageContent::Unsupported(_) => None,
    }
}

fn apply_local_path(content: &mut MessageContent, path: PathBuf) {
    match content {
        MessageContent::Image { local_path, .. }
        | MessageContent::Sticker { local_path, .. }
        | MessageContent::Video { local_path, .. }
        | MessageContent::Audio { local_path, .. }
        | MessageContent::File { local_path, .. } => {
            *local_path = Some(path);
        }
        MessageContent::Text(_)
        | MessageContent::Location { .. }
        | MessageContent::Flex { .. }
        | MessageContent::Call { .. }
        | MessageContent::Contact { .. }
        | MessageContent::ChatEvent { .. }
        | MessageContent::Unsupported(_) => {}
    }
}

fn extract_video_preview_path(content: &MessageContent) -> Option<PathBuf> {
    match content {
        MessageContent::Video {
            preview_local_path, ..
        } => preview_local_path.clone(),
        _ => None,
    }
}

fn apply_video_preview_path(content: &mut MessageContent, path: PathBuf) {
    if let MessageContent::Video {
        preview_local_path, ..
    } = content
    {
        *preview_local_path = Some(path);
    }
}

/// Top-level `eframe::App` implementing the LINE_NUX desktop interface.
pub struct LineNuxApp {
    privacy: privacy::Privacy,
    base_paths: AppPaths,
    deferred_chat: Option<String>,
    desktop: crate::desktop::Desktop,
    dirty_drafts: HashMap<String, Instant>,
    bridge: BridgeHandle,
    paths: AppPaths,
    is_mock: bool,
    thai_font_name: Option<String>,
    settings: UiSettings,
    system_dark_mode: bool,
    settings_modal: SettingsModalState,
    sidebar_visible: bool,
    last_applied_theme: Option<(bool, AccentPreset, FontScale, bool)>,
    last_window_title: String,
    last_window_focused: Option<bool>,
    focus_from_notification: bool,
    active_tab: ChatFilterTab,
    quick_switcher: QuickSwitcherState,
    focus_search_requested: bool,
    qr_state: QrTextureState,
    emoji_cache: ColorEmojiCache,
    state: UiState,
    file_picker_tx: Sender<(String, StagedAttachment)>,
    file_picker_rx: Receiver<(String, StagedAttachment)>,
    toast_tx: Sender<(String, ToastKind)>,
    toast_rx: Receiver<(String, ToastKind)>,
}

impl LineNuxApp {
    /// Construct the application and immediately request session restoration from the backend.
    pub fn new(
        bridge: BridgeHandle,
        is_mock: bool,
        thai_font_name: Option<String>,
        paths: AppPaths,
        mut desktop: crate::desktop::Desktop,
    ) -> Self {
        let (file_picker_tx, file_picker_rx) = mpsc::channel();
        let (toast_tx, toast_rx) = mpsc::channel();
        let mut settings = UiSettings::load(&paths.config_dir);
        settings.autostart = desktop.autostart();
        if let Err(err) = desktop.configure(&mut settings) {
            tracing::warn!("Desktop setup failed: {err}");
        }
        let system_dark_mode = detect_system_dark_mode();
        bridge.send(UiCommand::UpdateNotificationSound(
            settings.notification_sound_config(),
        ));
        bridge.send(UiCommand::UpdateDesktopNotification(
            settings.desktop_notification_config(),
        ));
        let privacy = privacy::Privacy::load(&paths.config_dir);
        bridge
            .concealed
            .store(privacy.covered(), std::sync::atomic::Ordering::Release);
        if privacy.covered() {
            bridge.send(UiCommand::WindowFocusChanged(false));
        }
        bridge.send(UiCommand::RestoreSession);

        Self {
            privacy,
            base_paths: paths.clone(),
            deferred_chat: None,
            desktop,
            dirty_drafts: HashMap::new(),
            bridge,
            paths,
            is_mock,
            thai_font_name,
            settings,
            system_dark_mode,
            settings_modal: SettingsModalState::default(),
            sidebar_visible: true,
            last_applied_theme: None,
            last_window_title: format_window_title(is_mock, 0),
            last_window_focused: None,
            focus_from_notification: false,
            active_tab: ChatFilterTab::All,
            quick_switcher: QuickSwitcherState::default(),
            focus_search_requested: false,
            qr_state: QrTextureState::default(),
            emoji_cache: ColorEmojiCache::new(),
            state: UiState::default(),
            file_picker_tx,
            file_picker_rx,
            toast_tx,
            toast_rx,
        }
    }

    fn persist_settings(&mut self) {
        if let Err(err) = self.desktop.configure(&mut self.settings) {
            self.state.toast = Some((
                format!("ตั้งค่าเริ่มโปรแกรมไม่ได้ {err}"),
                ToastKind::Error,
                Instant::now(),
            ));
        }
        self.bridge.send(UiCommand::UpdateNotificationSound(
            self.settings.notification_sound_config(),
        ));
        self.bridge.send(UiCommand::UpdateDesktopNotification(
            self.settings.desktop_notification_config(),
        ));
        if let Err(err) = self.settings.save(&self.paths.config_dir) {
            tracing::warn!(error = %err, "Failed to persist UI settings");
        }
    }

    fn persist_tabs(&self) {
        self.bridge.send(UiCommand::SaveOpenTabs {
            json: self.state.tab_manager.to_json(),
        });
    }

    fn save_drafts(&mut self, force: bool) {
        self.dirty_drafts.retain(|mid, changed| {
            if !force && changed.elapsed() < Duration::from_millis(500) {
                return true;
            }
            if let Some(text) = self.state.drafts_by_chat.get(mid) {
                self.bridge.send(UiCommand::SaveDraft {
                    chat_mid: mid.clone(),
                    text: text.clone(),
                });
            }
            false
        });
    }

    fn dispatch_command(&mut self, cmd: UiCommand) {
        match &cmd {
            UiCommand::JumpToMessage { chat_mid, .. } => {
                self.dispatch_command(UiCommand::SelectChat {
                    chat_mid: chat_mid.clone(),
                });
            }
            UiCommand::DownloadMedia {
                open_after: false, ..
            } => {
                self.state.manager.downloads_open = true;
            }
            UiCommand::SendText { chat_mid, .. } => {
                // The outbox transaction deletes the saved draft atomically.
                self.dirty_drafts.remove(chat_mid);
            }
            UiCommand::SelectChat { chat_mid } => {
                if self.state.contexts.remove(chat_mid).is_some() {
                    self.state
                        .scroll_to_bottom_frames
                        .insert(chat_mid.clone(), 4);
                }
                if self.state.tab_manager.open_or_focus(chat_mid.clone()) {
                    self.persist_tabs();
                }
            }
            UiCommand::Logout => {
                self.dirty_drafts.clear();
                self.qr_state.clear();
                self.emoji_cache.clear();
                for list in self.state.staged_attachments_by_chat.values() {
                    for att in list {
                        chat_view::cleanup_ephemeral_staged_file(
                            att.path(),
                            &self.paths.images_dir,
                        );
                    }
                }
                self.state.tab_manager.clear();
                self.state.staged_attachments_by_chat.clear();
                self.state.scroll_to_bottom_frames.clear();
                self.state.sticker_picker_open_by_chat.clear();
                self.state.chat_view_states.clear();
                self.state.messages_by_chat.clear();
                self.state.read_receipts_by_chat.clear();
                self.state.announcements_by_chat.clear();
                self.state.contexts.clear();
                self.state.chats.clear();
                self.state.search_results.clear();
                self.state.preview_image.close();
                self.state.automation.open = false;
                while self.state.manager.dismiss() {}
                self.state.organizer.close_all();
                self.quick_switcher.close();
                self.settings_modal.close();
                self.state.auth_state = AuthState::Initializing;
            }
            _ => {}
        }
        self.bridge.send(cmd);
    }

    fn handle_tab_action(&mut self, action: TabBarAction) {
        let prev_active = self.state.active_chat_mid().map(str::to_string);
        let prev_mids: HashSet<String> = self
            .state
            .tab_manager
            .tabs()
            .iter()
            .map(|t| t.chat_mid.clone())
            .collect();

        let (changed, next_active) = match action {
            TabBarAction::Activate(chat_mid) => {
                let changed = self.state.tab_manager.open_or_focus(chat_mid);
                (changed, self.state.active_chat_mid().map(str::to_string))
            }
            TabBarAction::Close(chat_mid) => self.state.tab_manager.close_tab(&chat_mid),
            TabBarAction::TogglePin(chat_mid) => {
                let changed = self.state.tab_manager.toggle_pin(&chat_mid);
                (changed, self.state.active_chat_mid().map(str::to_string))
            }
            TabBarAction::CloseOthers(keep_mid) => {
                self.state.tab_manager.close_other_tabs(&keep_mid)
            }
            TabBarAction::CloseAllUnpinned => self.state.tab_manager.close_all_unpinned(),
            TabBarAction::Reorder {
                chat_mid,
                target_index,
            } => {
                let changed = self.state.tab_manager.move_tab(&chat_mid, target_index);
                (changed, self.state.active_chat_mid().map(str::to_string))
            }
        };

        if changed {
            self.persist_tabs();
        }

        let remaining_mids: HashSet<&str> = self
            .state
            .tab_manager
            .tabs()
            .iter()
            .map(|t| t.chat_mid.as_str())
            .collect();
        for mid in prev_mids {
            if !remaining_mids.contains(mid.as_str()) {
                self.state.sticker_picker_open_by_chat.remove(&mid);
                self.state.chat_view_states.remove(&mid);
                self.state.contexts.remove(&mid);
                self.state.messages_by_chat.remove(&mid);
                self.state.read_receipts_by_chat.remove(&mid);
                self.state.announcements_by_chat.remove(&mid);
                self.state.scroll_to_bottom_frames.remove(&mid);
            }
        }

        if next_active != prev_active {
            match next_active {
                Some(chat_mid) => self.bridge.send(UiCommand::SelectChat { chat_mid }),
                None => self.bridge.send(UiCommand::ClearActiveChat),
            }
        }
    }

    fn drain_channels(&mut self, ctx: &egui::Context) {
        for event in self.bridge.drain_events() {
            if let BackendEvent::NotificationClicked { chat_mid } = event {
                self.dispatch_command(UiCommand::SelectChat { chat_mid });
                self.focus_from_notification = true;
                continue;
            }
            if let BackendEvent::AccountDatabase(db) = &event {
                self.paths.db_path = db.clone();
            }
            if let BackendEvent::AuthStateChanged(AuthState::LoggedIn { my_mid, .. }) = &event {
                let db = self.paths.db_path.clone();
                self.paths = self.base_paths.for_account(my_mid);
                self.paths.db_path = db;
            }
            let is_tabs_restored = matches!(event, BackendEvent::OpenTabsRestored { .. });
            if matches!(event, BackendEvent::MediaCacheCleared { .. }) {
                ctx.forget_all_images();
                flex_view::clear_remote_image_cache();
                self.emoji_cache.clear();
                self.settings_modal.cached_storage_bytes = None;
            }
            if matches!(event, BackendEvent::AuthStateChanged(AuthState::LoggedOut)) {
                ctx.memory_mut(|m| {
                    m.data.clear();
                    m.close_popup();
                });
                ctx.forget_all_images();
                flex_view::clear_remote_image_cache();
                self.emoji_cache.clear();
                self.dirty_drafts.clear();
                self.deferred_chat = None;
                self.paths = self.base_paths.clone();
                self.settings_modal.cached_storage_bytes = None;
                self.quick_switcher = Default::default();
                (self.file_picker_tx, self.file_picker_rx) = mpsc::channel();
                (self.toast_tx, self.toast_rx) = mpsc::channel();
                self.qr_state.clear();
                self.quick_switcher.close();
                self.settings_modal.close();
            }
            if let BackendEvent::DraftSaveFailed { chat_mid, .. } = &event {
                self.dirty_drafts.insert(chat_mid.clone(), Instant::now());
            }
            self.state.apply_event(event);
            if is_tabs_restored {
                if let Some(mid) = self.state.active_chat_mid().map(str::to_string) {
                    if self.privacy.covered() {
                        self.deferred_chat = Some(mid);
                    } else {
                        self.bridge.send(UiCommand::SelectChat { chat_mid: mid });
                    }
                }
            }
        }

        while let Ok((chat_mid, attachment)) = self.file_picker_rx.try_recv() {
            let images_dir = self.paths.images_dir.clone();
            let list = self
                .state
                .staged_attachments_by_chat
                .entry(chat_mid)
                .or_default();
            if list.contains(&attachment) {
                chat_view::cleanup_ephemeral_staged_file(attachment.path(), &images_dir);
            } else {
                list.push(attachment);
            }
        }

        while let Ok((msg, kind)) = self.toast_rx.try_recv() {
            self.state.toast = Some((msg, kind, Instant::now()));
        }
    }

    fn handle_shortcuts(&mut self, ctx: &egui::Context, pending_cmds: &mut Vec<UiCommand>) {
        let (tab_action, should_persist_tabs) = handle_shortcuts_with(
            ctx,
            &mut self.state,
            &mut self.settings_modal,
            &mut self.quick_switcher,
            &mut self.focus_search_requested,
            self.active_tab,
            self.settings.hide_empty_chats,
            &self.paths.images_dir,
            pending_cmds,
        );
        if should_persist_tabs {
            self.persist_tabs();
        }
        if let Some(action) = tab_action {
            self.handle_tab_action(action);
        }
    }

    fn render_toast(&mut self, ctx: &egui::Context, palette: &LinePalette) {
        let Some((msg, kind, created_at)) = self.state.toast.clone() else {
            return;
        };

        if kind == ToastKind::Info && !self.settings.in_app_toasts {
            self.state.toast = None;
            return;
        }

        let lifetime = match kind {
            ToastKind::Info => INFO_TOAST_DURATION,
            ToastKind::Error => ERROR_TOAST_DURATION,
        };
        let elapsed = created_at.elapsed();
        if elapsed >= lifetime {
            self.state.toast = None;
            return;
        }

        // Sleep until the toast expires instead of waking the UI at 4 Hz.
        ctx.request_repaint_after(lifetime - elapsed);

        let (bg, fg, border_color) = match kind {
            ToastKind::Info => (palette.info_bg, palette.info_text, palette.border),
            ToastKind::Error => (palette.error_bg, palette.error_text, palette.error_text),
        };

        let mut dismiss = false;
        Area::new(Id::new("line_nux_toast"))
            .anchor(Align2::RIGHT_TOP, [-16.0, 16.0])
            .order(Order::Foreground)
            .show(ctx, |ui| {
                Frame::new()
                    .fill(bg)
                    .stroke(Stroke::new(1.0_f32, border_color))
                    .corner_radius(CornerRadius::same(10))
                    .inner_margin(Margin::symmetric(14, 10))
                    .show(ui, |ui| {
                        ui.set_max_width(360.0);
                        ui.horizontal(|ui| {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(msg).small().strong().color(fg),
                                )
                                .wrap(),
                            );
                            if ui
                                .small_button(RichText::new("✕").color(fg))
                                .clicked()
                            {
                                dismiss = true;
                            }
                        });
                    });
            });

        if dismiss {
            self.state.toast = None;
        }
    }
}

fn render_outbox<'a>(
    ui: &mut egui::Ui,
    items: impl Iterator<Item = &'a PendingText>,
    palette: &LinePalette,
    on_cmd: &mut dyn FnMut(UiCommand),
) {
    let mut items = items.peekable();
    if items.peek().is_none() {
        return;
    }
    TopBottomPanel::bottom("text_outbox").show_inside(ui, |ui| {
        egui::ScrollArea::vertical()
            .max_height(110.0)
            .show(ui, |ui| {
                for item in items {
                    ui.push_id(item.id, |ui| {
                        ui.horizontal_wrapped(|ui| {
                            if item.sending {
                                ui.spinner();
                                ui.label("กำลังส่ง");
                            } else {
                                ui.colored_label(
                                    palette.error_text,
                                    "ยังไม่ยืนยันการส่ง · ตรวจแชตก่อนส่งซ้ำ",
                                );
                                if ui.button("ส่งอีกครั้ง").clicked() {
                                    on_cmd(UiCommand::RetryText(item.id));
                                }
                                if ui.button("ลบจากคิว").clicked() {
                                    on_cmd(UiCommand::DiscardText(item.id));
                                }
                            }
                        });
                        ui.add(egui::Label::new(&item.text).truncate())
                            .on_hover_text(&item.text);
                    });
                }
            });
    });
}

#[allow(clippy::too_many_arguments)]
fn handle_shortcuts_with(
    ctx: &egui::Context,
    state: &mut UiState,
    settings_modal: &mut SettingsModalState,
    quick_switcher: &mut QuickSwitcherState,
    focus_search_requested: &mut bool,
    active_tab: ChatFilterTab,
    hide_empty_chats: bool,
    images_dir: &Path,
    pending_cmds: &mut Vec<UiCommand>,
) -> (Option<TabBarAction>, bool) {
    let blocking_modal_open = settings_modal.open || state.preview_image.path.is_some();

    // Ctrl+K / Command+K toggles Quick Switcher (and closes Settings so it isn't hidden behind it).
    if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::K)) {
        if quick_switcher.open {
            quick_switcher.close();
        } else {
            settings_modal.close();
            quick_switcher.open();
        }
        return (None, false);
    }

    if !blocking_modal_open {
        if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND | Modifiers::SHIFT, Key::A)) {
            state
                .automation
                .show(state.tab_manager.active_chat_mid());
            return (None, false);
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND | Modifiers::SHIFT, Key::F)) {
            state
                .manager
                .browser
                .start(None, false, &mut |cmd| pending_cmds.push(cmd));
            return (None, false);
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::G)) {
            let mid = state.active_chat_mid().map(str::to_owned);
            state
                .manager
                .browser
                .start(mid, true, &mut |cmd| pending_cmds.push(cmd));
            return (None, false);
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::D)) {
            state.manager.downloads_open = !state.manager.downloads_open;
            return (None, false);
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::B)) {
            state.organizer.saved_open = !state.organizer.saved_open;
            return (None, false);
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::J)) {
            state.organizer.replies_open = !state.organizer.replies_open;
            return (None, false);
        }
        // Ctrl+F / Command+F focuses sidebar search
        if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::F)) {
            quick_switcher.close();
            *focus_search_requested = true;
            return (None, false);
        }

        // Tab & sidebar navigation shortcuts when Quick Switcher is closed
        if !quick_switcher.open {
            // Ctrl+Shift+S / Command+Shift+S captures an interactive screenshot for active chat
            if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND | Modifiers::SHIFT, Key::S)) {
                if let Some(active_mid) = state.active_chat_mid().map(str::to_string) {
                    pending_cmds.push(UiCommand::CaptureScreenshot {
                        chat_mid: active_mid,
                    });
                }
                return (None, false);
            }

            // Ctrl+W / Command+W closes active unpinned tab
            if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::W)) {
                if let Some(active_mid) = state.active_chat_mid().map(str::to_string) {
                    if !state.tab_manager.is_pinned(&active_mid) {
                        return (Some(TabBarAction::Close(active_mid)), false);
                    }
                }
                return (None, false);
            }

            // Ctrl+Tab / Ctrl+Shift+Tab cycles open tabs
            let tab_delta = ctx.input_mut(|i| {
                if i.consume_key(Modifiers::CTRL | Modifiers::SHIFT, Key::Tab) {
                    Some(-1isize)
                } else if i.consume_key(Modifiers::CTRL, Key::Tab) {
                    Some(1isize)
                } else {
                    None
                }
            });
            if let Some(delta) = tab_delta {
                let prev = state.active_chat_mid().map(str::to_string);
                if let Some(next_mid) = state.tab_manager.cycle_active(delta) {
                    if prev.as_deref() != Some(next_mid.as_str()) {
                        pending_cmds.push(UiCommand::SelectChat { chat_mid: next_mid });
                        return (None, true);
                    }
                }
                return (None, false);
            }

            let alt_delta = ctx.input_mut(|i| {
                if i.consume_key(Modifiers::ALT, Key::ArrowUp) {
                    Some(-1isize)
                } else if i.consume_key(Modifiers::ALT, Key::ArrowDown) {
                    Some(1isize)
                } else {
                    None
                }
            });

            if let Some(delta) = alt_delta {
                let visible = chat_list::filter_chats(
                    &state.chats,
                    active_tab,
                    hide_empty_chats,
                    &state.search_query,
                );
                let visible: Vec<_> = visible
                    .into_iter()
                    .filter(|c| state.organizer.includes(&c.chat_mid))
                    .collect();
                if !visible.is_empty() {
                    let target_idx = match state.active_chat_mid() {
                        Some(current_mid) => {
                            if let Some(pos) =
                                visible.iter().position(|c| c.chat_mid == current_mid)
                            {
                                let mut idx = pos;
                                quick_switcher::move_selection(&mut idx, visible.len(), delta);
                                idx
                            } else {
                                0
                            }
                        }
                        None => {
                            if delta < 0 {
                                visible.len() - 1
                            } else {
                                0
                            }
                        }
                    };
                    pending_cmds.push(UiCommand::SelectChat {
                        chat_mid: visible[target_idx].chat_mid.clone(),
                    });
                }
            }
        }
    }

    // Escape dismisses active overlays/inputs in strict priority order
    if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
        if tab_bar::cancel_active_drag(ctx) {
            // Cancelled active tab drag gesture.
        } else if state.preview_image.path.is_some() {
            state.preview_image.close();
        } else if state.automation.open {
            state.automation.open = false;
        } else if state.manager.dismiss() {
            // Closed the top message-management window.
        } else if state.organizer.dismiss() {
            // Closed the top organizer window (replies -> saved -> folders).
        } else if settings_modal.open {
            settings_modal.close();
        } else if quick_switcher.open {
            quick_switcher.close();
        } else if let Some(active_mid) = state.active_chat_mid().map(str::to_string) {
            if state
                .chat_view_states
                .get_mut(&active_mid)
                .and_then(|v| v.selection.take())
                .is_some()
            {
                return (None, false);
            }
            if state
                .chat_view_states
                .get(&active_mid)
                .is_some_and(|vs| vs.confirm_unsend_msg_id.is_some())
            {
                if let Some(vs) = state.chat_view_states.get_mut(&active_mid) {
                    vs.confirm_unsend_msg_id = None;
                }
            } else if state
                .chat_view_states
                .get(&active_mid)
                .is_some_and(|vs| vs.reaction_picker_msg_id.is_some())
            {
                if let Some(vs) = state.chat_view_states.get_mut(&active_mid) {
                    vs.reaction_picker_msg_id = None;
                }
            } else if state
                .chat_view_states
                .get(&active_mid)
                .is_some_and(|vs| vs.in_chat_search_open)
            {
                if let Some(vs) = state.chat_view_states.get_mut(&active_mid) {
                    vs.in_chat_search_open = false;
                    vs.in_chat_search_query.clear();
                    vs.in_chat_search_match_idx = 0;
                }
            } else if state
                .staged_attachments_by_chat
                .get(&active_mid)
                .is_some_and(|list| !list.is_empty())
            {
                if let Some(list) = state.staged_attachments_by_chat.remove(&active_mid) {
                    for att in list {
                        chat_view::cleanup_ephemeral_staged_file(att.path(), images_dir);
                    }
                }
            } else if state
                .chat_view_states
                .get(&active_mid)
                .is_some_and(|vs| vs.reply_target_id.is_some())
            {
                if let Some(vs) = state.chat_view_states.get_mut(&active_mid) {
                    vs.reply_target_id = None;
                }
            } else if state
                .chat_view_states
                .get(&active_mid)
                .is_some_and(|vs| vs.emoji_picker_open)
            {
                if let Some(vs) = state.chat_view_states.get_mut(&active_mid) {
                    vs.emoji_picker_open = false;
                }
            } else if state.sticker_picker_open_by_chat.remove(&active_mid) {
                // Dismissed sticker picker for active tab.
            } else if !state.search_query.is_empty() {
                state.search_query.clear();
                state.last_searched_query.clear();
                state.search_results.clear();
            }
        } else if !state.search_query.is_empty() {
            state.search_query.clear();
            state.last_searched_query.clear();
            state.search_results.clear();
        }
    }

    (None, false)
}

impl eframe::App for LineNuxApp {
    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.save_drafts(true);
        let (tx, rx) = mpsc::channel();
        self.bridge.send(UiCommand::Flush(tx));
        if rx.recv_timeout(Duration::from_secs(3)).is_err() {
            tracing::warn!("Could not confirm pending writes before exit");
        }
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.privacy.update(
            ctx,
            self.desktop.hidden || ctx.input(|i| i.viewport().minimized == Some(true)),
        );
        let mut covered = self.privacy.covered();
        self.bridge
            .concealed
            .store(covered, std::sync::atomic::Ordering::Release);
        self.drain_channels(ctx);
        if self.focus_from_notification {
            self.focus_from_notification = false;
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        }
        ctx.input_mut(|i| normalize_ime_commit_events(&mut i.events));

        // Sync native window unread badge title when total unread count changes
        let logged_in = matches!(self.state.auth_state, AuthState::LoggedIn { .. });
        let total_unread_for_title = if logged_in && !covered {
            self.state.chats.iter().map(|c| c.unread_count).sum()
        } else {
            0
        };
        if let Some(chat_mid) = self
            .desktop
            .update(ctx, &self.settings, total_unread_for_title)
        {
            if !covered
                && logged_in
                && self
                    .state
                    .chats
                    .iter()
                    .any(|chat| chat.chat_mid == chat_mid)
            {
                self.settings_modal.close();
                self.quick_switcher.close();
                self.dispatch_command(UiCommand::SelectChat { chat_mid });
            }
        }
        if self.desktop.hidden && !covered {
            self.privacy.update(ctx, true);
            covered = self.privacy.covered();
            self.bridge
                .concealed
                .store(covered, std::sync::atomic::Ordering::Release);
        }
        self.settings_modal.desktop = self.desktop.status.clone();
        if covered {
            self.desktop.set_badge(0);
        }
        let desired_title = format_window_title(self.is_mock, if covered { 0 } else { total_unread_for_title });
        if desired_title != self.last_window_title {
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(desired_title.clone()));
            self.last_window_title = desired_title;
        }

        // Track OS window focus transitions for desktop notification suppression & auto-read
        if let Some(focused) = ctx.input(|i| {
            if covered || self.desktop.hidden || i.viewport().minimized == Some(true) {
                Some(false)
            } else {
                i.viewport().focused
            }
        }) {
            if self.last_window_focused != Some(focused) {
                self.last_window_focused = Some(focused);
                self.bridge.send(UiCommand::WindowFocusChanged(focused));
            }
        }

        let effective_dark = self.settings.effective_dark_mode(self.system_dark_mode);
        let desired_theme = (
            effective_dark,
            self.settings.accent_preset,
            self.settings.font_scale,
            self.settings.animations_enabled,
        );
        if self.last_applied_theme != Some(desired_theme) {
            apply_theme_with_options(
                ctx,
                effective_dark,
                self.settings.accent_preset,
                self.settings.font_scale,
                self.settings.animations_enabled,
            );
            ctx.send_viewport_cmd(egui::ViewportCommand::SetTheme(if effective_dark {
                egui::SystemTheme::Dark
            } else {
                egui::SystemTheme::Light
            }));
            self.last_applied_theme = Some(desired_theme);
        }
        let palette =
            LinePalette::for_theme_with_accent(effective_dark, self.settings.accent_preset);

        if covered {
            self.settings_modal.close();
            self.save_drafts(true);
            self.privacy.screen(ctx);
            return;
        }
        if let Some(chat_mid) = self.deferred_chat.take() {
            self.bridge.send(UiCommand::SelectChat { chat_mid });
        }
        let mut pending_cmds: Vec<UiCommand> = Vec::new();
        let mut pending_toast: Option<(String, ToastKind)> = None;
        let mut settings_dirty = false;

        if matches!(self.state.auth_state, AuthState::LoggedIn { .. }) {
            self.handle_shortcuts(ctx, &mut pending_cmds);
        }

        let mut on_cmd = |cmd: UiCommand| pending_cmds.push(cmd);
        let mut on_toast = |msg: String, kind: ToastKind| {
            pending_toast = Some((msg, kind));
        };

        match self.state.auth_state.clone() {
            AuthState::LoggedIn {
                my_mid,
                display_name,
            } => {
                if !matches!(self.state.connection_state, ConnectionState::Connected) {
                    let (banner_bg, banner_fg, status_text) = match &self.state.connection_state {
                        ConnectionState::Reconnecting { attempt } => (
                            palette.warning_bg,
                            palette.warning_text,
                            format!("กำลังเชื่อมต่อใหม่... (ครั้งที่ {attempt})"),
                        ),
                        ConnectionState::Disconnected(reason) => (
                            palette.error_bg,
                            palette.error_text,
                            if reason.trim().is_empty() {
                                "ขาดการเชื่อมต่อจากเซิร์ฟเวอร์ LINE".to_string()
                            } else {
                                format!("ขาดการเชื่อมต่อ: {reason}")
                            },
                        ),
                        ConnectionState::Connected => unreachable!(),
                    };

                    TopBottomPanel::top("connection_status_banner")
                        .frame(
                            Frame::new()
                                .fill(banner_bg)
                                .inner_margin(Margin::symmetric(14, 6)),
                        )
                        .show(ctx, |ui| {
                            ui.horizontal(|ui| {
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    if ui
                                        .add(
                                            Button::new(
                                                RichText::new("เชื่อมต่อใหม่")
                                                    .small()
                                                    .strong()
                                                    .color(banner_fg),
                                            )
                                            .fill(palette.surface_bg)
                                            .stroke(Stroke::new(1.0_f32, banner_fg))
                                            .corner_radius(CornerRadius::same(6)),
                                        )
                                        .on_hover_cursor(CursorIcon::PointingHand)
                                        .clicked()
                                    {
                                        on_cmd(UiCommand::ReconnectNow);
                                    }

                                    ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                                        if matches!(
                                            self.state.connection_state,
                                            ConnectionState::Reconnecting { .. }
                                        ) {
                                            ui.spinner();
                                        }
                                        ui.label(
                                            RichText::new(status_text)
                                                .small()
                                                .strong()
                                                .color(banner_fg),
                                        );
                                    });
                                });
                            });
                        });
                }

                if self.state.automation.has_status() {
                    TopBottomPanel::top("automation_status").show(ctx, |ui| {
                        ui.horizontal_wrapped(|ui| self.state.automation.status(ui));
                    });
                }
                let my_avatar_path = self
                    .state
                    .chats
                    .iter()
                    .find(|c| c.chat_mid == my_mid)
                    .and_then(|c| c.avatar_local_path.clone());
                let total_unread: u32 = self.state.chats.iter().map(|c| c.unread_count).sum();
                let layout_mode = compute_layout_mode(ctx.screen_rect().width());
                let is_compact = layout_mode == LayoutMode::Compact;
                let show_nav_rail = match layout_mode {
                    LayoutMode::Large | LayoutMode::Medium => !self.settings.nav_rail_collapsed,
                    LayoutMode::Compact => false,
                };
                let compact_rail = match layout_mode {
                    LayoutMode::Large => self.settings.compact_mode,
                    LayoutMode::Medium | LayoutMode::Compact => true,
                };

                if show_nav_rail {
                    if let Some(rail_action) = nav_rail::render_nav_rail(
                        ctx,
                        &display_name,
                        &my_mid,
                        my_avatar_path.as_deref(),
                        self.is_mock,
                        self.active_tab,
                        total_unread,
                        effective_dark,
                        self.settings_modal.open,
                        self.sidebar_visible,
                        compact_rail,
                        &palette,
                    ) {
                        match rail_action {
                            NavRailAction::SelectFilter(tab) => {
                                self.active_tab = tab;
                                self.sidebar_visible = true;
                            }
                            NavRailAction::OpenQuickSwitcher => {
                                self.quick_switcher.open();
                            }
                            NavRailAction::ToggleTheme => {
                                self.settings.theme_mode = if effective_dark {
                                    ThemeMode::Light
                                } else {
                                    ThemeMode::Dark
                                };
                                settings_dirty = true;
                            }
                            NavRailAction::ToggleSidebar => {
                                self.sidebar_visible = !self.sidebar_visible;
                            }
                            NavRailAction::OpenSettings => {
                                if self.settings_modal.open {
                                    self.settings_modal.close();
                                } else {
                                    self.settings_modal.open_default();
                                }
                            }
                        }
                    }
                }

                let compact_showing_chat = is_compact && self.state.active_chat_mid().is_some();
                let show_side_chat_list = !is_compact && (self.sidebar_visible || !show_nav_rail);

                let mut open_settings_requested = false;
                if show_side_chat_list {
                    let mut hide_empty_proxy = self.settings.hide_empty_chats;
                    let mut nav_rail_collapsed_proxy = self.settings.nav_rail_collapsed;
                    let mut on_open_settings = || {
                        open_settings_requested = true;
                    };

                    let max_sidebar_w = match layout_mode {
                        LayoutMode::Large => settings::MAX_SIDEBAR_WIDTH,
                        LayoutMode::Medium | LayoutMode::Compact => 320.0,
                    };
                    let default_sidebar_w = self
                        .settings
                        .sidebar_width
                        .clamp(settings::MIN_SIDEBAR_WIDTH, max_sidebar_w);

                    let panel_resp = SidePanel::left("chat_list_panel")
                        .resizable(true)
                        .default_width(default_sidebar_w)
                        .min_width(settings::MIN_SIDEBAR_WIDTH)
                        .max_width(max_sidebar_w)
                        .frame(
                            Frame::new()
                                .fill(palette.sidebar_bg)
                                .stroke(Stroke::new(1.0_f32, palette.border)),
                        )
                        .show(ctx, |ui| {
                            chat_list::render_chat_list(
                                ui,
                                self.is_mock,
                                self.settings.chat_density,
                                &mut self.active_tab,
                                &mut hide_empty_proxy,
                                &mut nav_rail_collapsed_proxy,
                                &mut self.quick_switcher,
                                &mut self.focus_search_requested,
                                &palette,
                                &self.state.chats,
                                &self.state.drafts_by_chat,
                                &self.state.outbox,
                                &mut self.state.organizer,
                                &mut self.state.manager,
                                &mut self.state.automation,
                                &self.state.tab_manager,
                                &mut self.state.search_query,
                                &mut self.state.last_searched_query,
                                &mut self.state.search_results,
                                &mut on_open_settings,
                                &mut on_cmd,
                            );
                        });

                    if hide_empty_proxy != self.settings.hide_empty_chats {
                        self.settings.hide_empty_chats = hide_empty_proxy;
                        settings_dirty = true;
                    }
                    if nav_rail_collapsed_proxy != self.settings.nav_rail_collapsed {
                        self.settings.nav_rail_collapsed = nav_rail_collapsed_proxy;
                        settings_dirty = true;
                    }
                    if layout_mode == LayoutMode::Large && !self.settings_modal.open {
                        let actual_w = panel_resp.response.rect.width().clamp(
                            settings::MIN_SIDEBAR_WIDTH,
                            settings::MAX_SIDEBAR_WIDTH,
                        );
                        if (actual_w - self.settings.sidebar_width).abs() > 1.0 {
                            self.settings.sidebar_width = actual_w;
                            settings_dirty = true;
                        }
                    }
                }

                let active_mid = self.state.active_chat_mid().map(str::to_string);
                let selected_chat = active_mid
                    .as_deref()
                    .and_then(|mid| self.state.chats.iter().find(|c| c.chat_mid == mid))
                    .cloned();

                let messages_slice: Vec<ChatMessage> = active_mid
                    .as_deref()
                    .and_then(|mid| {
                        self.state
                            .contexts
                            .get(mid)
                            .or_else(|| self.state.messages_by_chat.get(mid))
                    })
                    .cloned()
                    .unwrap_or_default();
                let read_receipts_slice: Vec<ReadReceipt> = active_mid
                    .as_deref()
                    .and_then(|mid| self.state.read_receipts_by_chat.get(mid))
                    .cloned()
                    .unwrap_or_default();
                let announcements_slice: Vec<ChatAnnouncement> = active_mid
                    .as_deref()
                    .and_then(|mid| self.state.announcements_by_chat.get(mid))
                    .cloned()
                    .unwrap_or_default();

                let mut draft = active_mid
                    .as_ref()
                    .and_then(|mid| self.state.drafts_by_chat.get(mid))
                    .cloned()
                    .unwrap_or_default();
                let mut active_staged_attachments: Vec<StagedAttachment> = active_mid
                    .as_deref()
                    .and_then(|mid| self.state.staged_attachments_by_chat.get(mid).cloned())
                    .unwrap_or_default();
                let mut active_sticker_open = active_mid
                    .as_deref()
                    .is_some_and(|mid| self.state.sticker_picker_open_by_chat.contains(mid));
                let mut active_view_state = active_mid
                    .as_deref()
                    .and_then(|mid| self.state.chat_view_states.get(mid).cloned())
                    .unwrap_or_default();
                active_view_state.modal_open = self.settings_modal.open
                    || self.state.preview_image.path.is_some()
                    || self.quick_switcher.open;
                let active_is_pinned = active_mid
                    .as_deref()
                    .is_some_and(|mid| self.state.tab_manager.is_pinned(mid));

                let force_scroll_bottom = if let Some(mid) = active_mid.as_deref() {
                    if let Some(frames) = self.state.scroll_to_bottom_frames.get_mut(mid) {
                        if *frames > 0 {
                            *frames -= 1;
                            if *frames == 0 {
                                self.state.scroll_to_bottom_frames.remove(mid);
                            } else {
                                ctx.request_repaint();
                            }
                            true
                        } else {
                            self.state.scroll_to_bottom_frames.remove(mid);
                            false
                        }
                    } else {
                        false
                    }
                } else {
                    false
                };

                let mut tab_action: Option<TabBarAction> = None;
                let mut chat_view_action: Option<ChatViewAction> = None;

                if is_compact && !compact_showing_chat {
                    let mut hide_empty_proxy = self.settings.hide_empty_chats;
                    let mut nav_rail_collapsed_proxy = self.settings.nav_rail_collapsed;
                    let mut on_open_settings = || {
                        open_settings_requested = true;
                    };

                    CentralPanel::default()
                        .frame(Frame::new().fill(palette.sidebar_bg))
                        .show(ctx, |ui| {
                            chat_list::render_chat_list(
                                ui,
                                self.is_mock,
                                self.settings.chat_density,
                                &mut self.active_tab,
                                &mut hide_empty_proxy,
                                &mut nav_rail_collapsed_proxy,
                                &mut self.quick_switcher,
                                &mut self.focus_search_requested,
                                &palette,
                                &self.state.chats,
                                &self.state.drafts_by_chat,
                                &self.state.outbox,
                                &mut self.state.organizer,
                                &mut self.state.manager,
                                &mut self.state.automation,
                                &self.state.tab_manager,
                                &mut self.state.search_query,
                                &mut self.state.last_searched_query,
                                &mut self.state.search_results,
                                &mut on_open_settings,
                                &mut on_cmd,
                            );
                        });

                    if hide_empty_proxy != self.settings.hide_empty_chats {
                        self.settings.hide_empty_chats = hide_empty_proxy;
                        settings_dirty = true;
                    }
                    if nav_rail_collapsed_proxy != self.settings.nav_rail_collapsed {
                        self.settings.nav_rail_collapsed = nav_rail_collapsed_proxy;
                        settings_dirty = true;
                    }
                } else {
                    CentralPanel::default()
                        .frame(Frame::new().fill(palette.chat_bg))
                        .show(ctx, |ui| {
                            tab_action = tab_bar::render_tab_bar(
                                ui,
                                &self.state.tab_manager,
                                &self.state.chats,
                                &palette,
                            );
                            if let Some(mid) = active_mid.as_ref() {
                                active_view_state.showing_context =
                                    self.state.contexts.contains_key(mid);
                                TopBottomPanel::bottom("quick_reply_bar").show_inside(ui, |ui| {
                                    ui.horizontal_wrapped(|ui| {
                                        if ui.small_button("ตอบกลับสำเร็จรูป · Ctrl+J").clicked()
                                        {
                                            self.state.organizer.replies_open = true;
                                        }
                                        if ui.small_button("บันทึกไว้ · Ctrl+B").clicked()
                                        {
                                            self.state.organizer.saved_open = true;
                                        }
                                        ui.menu_button(
                                            "จัดการข้อความ",
                                            |ui| {
                                                if ui.button("เลือกหลายข้อความ").clicked()
                                                {
                                                    active_view_state.selection =
                                                        Some(Default::default());
                                                    ui.close_menu();
                                                }
                                                if ui.button("แกลเลอรีสื่อ · Ctrl+G").clicked()
                                                {
                                                    self.state.manager.browser.start(
                                                        Some(mid.clone()),
                                                        true,
                                                        &mut on_cmd,
                                                    );
                                                    ui.close_menu();
                                                }
                                                if ui.button("ค้นหาขั้นสูง · Ctrl+Shift+F").clicked()
                                                {
                                                    self.state.manager.browser.start(
                                                        Some(mid.clone()),
                                                        false,
                                                        &mut on_cmd,
                                                    );
                                                    ui.close_menu();
                                                }
                                                management::export_menu(ui, mid, &mut on_cmd);
                                                if ui.button("ดาวน์โหลด · Ctrl+D").clicked()
                                                {
                                                    self.state.manager.downloads_open = true;
                                                    ui.close_menu();
                                                }
                                            },
                                        );
                                        let active = self
                                            .state
                                            .manager
                                            .jobs
                                            .iter()
                                            .filter(|(_, s)| s.active())
                                            .count();
                                        if active > 0
                                            && ui
                                                .small_button(format!("กำลังโหลด {active}"))
                                                .clicked()
                                        {
                                            self.state.manager.downloads_open = true;
                                        }
                                        if self.state.manager.forwarding {
                                            ui.small("กำลังส่งต่อ…");
                                        }
                                    });
                                });
                                render_outbox(
                                    ui,
                                    self.state
                                        .outbox
                                        .values()
                                        .filter(|item| &item.chat_mid == mid),
                                    &palette,
                                    &mut on_cmd,
                                );
                            }
                            let force_scroll_bottom =
                                force_scroll_bottom && !active_view_state.showing_context;
                            let mut download_states = HashMap::new();
                            for (att, st) in &self.state.manager.jobs {
                                download_states
                                    .entry(att.id.clone())
                                    .or_insert_with(|| st.clone());
                            }
                            chat_view_action = chat_view::render_chat_view(
                                ui,
                                selected_chat.as_ref(),
                                &messages_slice,
                                &read_receipts_slice,
                                &announcements_slice,
                                Some(my_mid.as_str()),
                                self.settings.chat_density,
                                active_is_pinned,
                                is_compact,
                                &mut active_view_state,
                                &self.state.sticker_packs,
                                &mut self.state.selected_sticker_pack,
                                &self.state.sticker_paths,
                                &mut self.state.prefetched_stickers,
                                &download_states,
                                &palette,
                                &mut self.emoji_cache,
                                &mut draft,
                                &mut active_staged_attachments,
                                &mut active_sticker_open,
                                &mut self.state.preview_image,
                                &self.paths.images_dir,
                                force_scroll_bottom,
                                &self.file_picker_tx,
                                &mut on_cmd,
                                &mut on_toast,
                            );
                        });
                }

                if open_settings_requested {
                    self.settings_modal.open_default();
                }

                if let Some(mid) = active_mid {
                    if self
                        .state
                        .drafts_by_chat
                        .get(&mid)
                        .map(String::as_str)
                        .unwrap_or_default()
                        != draft
                    {
                        self.state.drafts_by_chat.insert(mid.clone(), draft);
                        self.dirty_drafts.insert(mid.clone(), Instant::now());
                    }
                    if active_staged_attachments.is_empty() {
                        self.state.staged_attachments_by_chat.remove(&mid);
                    } else {
                        self.state
                            .staged_attachments_by_chat
                            .insert(mid.clone(), active_staged_attachments);
                    }
                    if active_sticker_open {
                        self.state.sticker_picker_open_by_chat.insert(mid.clone());
                    } else {
                        self.state.sticker_picker_open_by_chat.remove(&mid);
                    }
                    if let Some((id, preview)) = active_view_state.reminder_request.take() {
                        self.state.automation.remind(mid.clone(), id, preview);
                    }
                    if !active_view_state.forward_request.is_empty() {
                        self.state.manager.forward = Some(management::Forward::new(
                            mid.clone(),
                            std::mem::take(&mut active_view_state.forward_request),
                        ));
                    }
                    self.state.chat_view_states.insert(mid, active_view_state);
                }

                if let Some(action) = tab_action {
                    self.handle_tab_action(action);
                }
                if let Some(action) = chat_view_action {
                    match action {
                        ChatViewAction::BackToList => {
                            if self.state.tab_manager.clear_active() {
                                self.persist_tabs();
                            }
                            self.sidebar_visible = true;
                            on_cmd(UiCommand::ClearActiveChat);
                        }
                        ChatViewAction::Tab(tab_act) => {
                            self.handle_tab_action(tab_act);
                        }
                    }
                }

                let target = self.state.active_chat_mid().map(str::to_owned);
                if let Some(text) = self
                    .state
                    .organizer
                    .windows(ctx, target.is_some(), &mut on_cmd)
                {
                    if let Some(mid) = target {
                        let draft = self.state.drafts_by_chat.entry(mid.clone()).or_default();
                        organizer::Organizer::append_reply(draft, &text);
                        let editor_id = Id::new(("chat_composer_input", &mid));
                        if let Some(mut editor) =
                            egui::widgets::text_edit::TextEditState::load(ctx, editor_id)
                        {
                            editor
                                .cursor
                                .set_char_range(Some(egui::text::CCursorRange::one(
                                    egui::text::CCursor::new(draft.chars().count()),
                                )));
                            editor.store(ctx, editor_id);
                        }
                        ctx.memory_mut(|m| m.request_focus(editor_id));
                        self.dirty_drafts.insert(mid, Instant::now());
                    }
                }
                if std::mem::take(&mut self.state.organizer.dirty) {
                    on_cmd(UiCommand::SaveChatTools(self.state.organizer.data.clone()));
                }
                self.state
                    .automation
                    .window(ctx, &self.state.chats, &my_mid, &mut on_cmd);
                self.state.manager.windows(
                    ctx,
                    &self.state.chats,
                    &mut self.state.preview_image,
                    &mut on_cmd,
                    &mut on_toast,
                );
                quick_switcher::render_quick_switcher(
                    ctx,
                    &mut self.quick_switcher,
                    &self.state.chats,
                    &palette,
                    &mut on_cmd,
                );

                chat_view::render_image_preview_modal(
                    ctx,
                    &mut self.state.preview_image,
                    &palette,
                    &self.toast_tx,
                    &mut on_toast,
                );

                if self.settings_modal.open
                    && settings::render_settings_modal(
                        ctx,
                        &mut self.settings_modal,
                        &mut self.privacy,
                        &mut self.settings,
                        self.system_dark_mode,
                        &display_name,
                        &my_mid,
                        my_avatar_path.as_deref(),
                        self.is_mock,
                        self.thai_font_name.as_deref(),
                        &self.paths,
                        &palette,
                        &mut on_cmd,
                        &mut on_toast,
                    )
                {
                    settings_dirty = true;
                }
            }

            _ => {
                let mut toggle_theme_requested = false;
                let mut on_toggle_theme = || {
                    toggle_theme_requested = true;
                };
                login_view::render_login_view(
                    ctx,
                    &self.state.auth_state,
                    self.state.qr_url.as_deref(),
                    &mut self.qr_state,
                    self.is_mock,
                    effective_dark,
                    &palette,
                    &mut on_toggle_theme,
                    &mut on_cmd,
                );
                if toggle_theme_requested {
                    self.settings.theme_mode = if effective_dark {
                        ThemeMode::Light
                    } else {
                        ThemeMode::Dark
                    };
                    settings_dirty = true;
                }
            }
        }

        if !self.settings_modal.open
            || self.settings_modal.active_tab != settings::SettingsTab::Privacy
        {
            self.privacy.clear_fields();
        }
        if self.privacy.covered() {
            self.bridge
                .concealed
                .store(true, std::sync::atomic::Ordering::Release);
            ctx.request_repaint();
        }
        if settings_dirty {
            self.persist_settings();
        }

        if let Some((msg, kind)) = pending_toast {
            self.state.toast = Some((msg, kind, Instant::now()));
        }

        for cmd in pending_cmds {
            self.dispatch_command(cmd);
        }

        self.save_drafts(false);
        if !self.dirty_drafts.is_empty() {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
        self.render_toast(ctx, &palette);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::ChatType;

    #[test]
    fn search_jump_survives_refresh_and_logout_clears_local_state() {
        let mut state = UiState::default();
        state.tab_manager.open_or_focus("a".into());
        state.apply_event(BackendEvent::DraftsLoaded(vec![("a".into(), "new".into())]));
        state.apply_event(BackendEvent::DraftSaveFailed {
            chat_mid: "a".into(),
            text: "old".into(),
        });
        assert_eq!(state.drafts_by_chat["a"], "old\nnew");
        let msg = ChatMessage {
            id: "old".into(),
            chat_mid: "a".into(),
            sender_mid: "b".into(),
            sender_name: None,
            is_outgoing: false,
            content: MessageContent::Text("ค้นหา".into()),
            created_at: 1,
            is_e2ee: false,
            reply_to_message_id: None,
            is_unsent: false,
            reactions: vec![],
        };
        state.apply_event(BackendEvent::MessageContext {
            chat_mid: "a".into(),
            message_id: "old".into(),
            messages: vec![msg],
        });
        state.apply_event(BackendEvent::MessagesLoaded {
            chat_mid: "a".into(),
            messages: vec![],
            prepend: false,
        });
        assert_eq!(state.contexts["a"][0].id, "old");
        assert_eq!(
            state.chat_view_states["a"].jump_to_message_id.as_deref(),
            Some("old")
        );
        state.apply_event(BackendEvent::MessageUnsent {
            chat_mid: "a".into(),
            message_id: "old".into(),
        });
        assert!(state.contexts["a"][0].is_unsent);
        state.apply_event(BackendEvent::AuthStateChanged(AuthState::LoggedOut));
        assert!(state.contexts.is_empty() && state.drafts_by_chat.is_empty());
    }

    #[test]
    fn file_uri_formats_unix_path() {
        let p = Path::new("/tmp/line_nux/stickers/1988.png");
        assert_eq!(file_uri(p), "file:///tmp/line_nux/stickers/1988.png");

        let special = Path::new("/tmp/my folder/a#b?c%20d.png");
        let uri = file_uri(special);
        assert_eq!(uri, "file:///tmp/my%20folder/a%23b%3Fc%2520d.png");
    }

    #[test]
    fn message_unsent_clears_search_announcements_preview_and_view_state() {
        let mut state = UiState::default();
        let img_path = PathBuf::from("/tmp/unsent_img.png");
        state.messages_by_chat.insert(
            "room".into(),
            vec![ChatMessage {
                id: "m1".into(),
                chat_mid: "room".into(),
                sender_mid: "me".into(),
                sender_name: None,
                is_outgoing: true,
                content: MessageContent::Image {
                    message_id: "m1".into(),
                    local_path: Some(img_path.clone()),
                },
                created_at: 1,
                is_e2ee: false,
                reply_to_message_id: None,
                is_unsent: false,
                reactions: vec![],
            }],
        );
        state.preview_image.open(img_path);
        state.search_results.push(SearchHit {
            message_id: "m1".into(),
            chat_mid: "room".into(),
            chat_name: "Room".into(),
            snippet: "hit".into(),
            created_at: 1,
        });
        state.announcements_by_chat.insert(
            "room".into(),
            vec![ChatAnnouncement {
                chat_mid: "room".into(),
                seq: 1,
                message_id: Some("m1".into()),
                text: "pinned".into(),
                creator_mid: Some("me".into()),
                created_at: 1,
            }],
        );
        state.chat_view_states.insert(
            "room".into(),
            ChatViewState {
                reply_target_id: Some("m1".into()),
                reaction_picker_msg_id: Some("m1".into()),
                confirm_unsend_msg_id: Some("m1".into()),
                jump_to_message_id: Some("m1".into()),
                ..Default::default()
            },
        );
        state
            .automation
            .remind("room".into(), "m1".into(), "preview".into());

        state.apply_event(BackendEvent::MessageUnsent {
            chat_mid: "room".into(),
            message_id: "m1".into(),
        });

        assert!(state.preview_image.path.is_none());
        assert!(state.search_results.is_empty());
        assert!(state.announcements_by_chat["room"].is_empty());
        let vs = &state.chat_view_states["room"];
        assert!(vs.reply_target_id.is_none());
        assert!(vs.reaction_picker_msg_id.is_none());
        assert!(vs.confirm_unsend_msg_id.is_none());
        assert!(vs.jump_to_message_id.is_none());
    }

    #[test]
    fn ctrl_k_closes_settings_and_esc_dismisses_organizer_first() {
        let ctx = egui::Context::default();
        let mut state = UiState::default();
        let mut settings_modal = SettingsModalState::default();
        let mut quick_switcher = QuickSwitcherState::default();
        let mut focus_search = false;
        let mut cmds = Vec::new();
        let tmp = tempfile::tempdir().unwrap();

        settings_modal.open_default();
        let ctrl_k = egui::RawInput {
            modifiers: Modifiers::COMMAND,
            events: vec![egui::Event::Key {
                key: Key::K,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::COMMAND,
            }],
            ..Default::default()
        };
        let _ = ctx.run(ctrl_k, |ctx| {
            handle_shortcuts_with(
                ctx,
                &mut state,
                &mut settings_modal,
                &mut quick_switcher,
                &mut focus_search,
                ChatFilterTab::All,
                false,
                tmp.path(),
                &mut cmds,
            );
        });
        assert!(!settings_modal.open);
        assert!(quick_switcher.open);

        // Esc dismisses Organizer windows before staged attachment / reply target / chat search.
        quick_switcher.close();
        state.tab_manager.open_or_focus("room".into());
        state.organizer.saved_open = true;
        state.organizer.replies_open = true;
        state.staged_attachments_by_chat.insert(
            "room".into(),
            vec![StagedAttachment::Image(tmp.path().join("keep.png"))],
        );
        state.chat_view_states.insert(
            "room".into(),
            ChatViewState {
                reply_target_id: Some("r1".into()),
                ..Default::default()
            },
        );
        let send_esc = |state: &mut UiState,
                        settings_modal: &mut SettingsModalState,
                        quick_switcher: &mut QuickSwitcherState,
                        focus_search: &mut bool,
                        cmds: &mut Vec<UiCommand>| {
            let esc = egui::RawInput {
                events: vec![egui::Event::Key {
                    key: Key::Escape,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: Modifiers::NONE,
                }],
                ..Default::default()
            };
            let _ = ctx.run(esc, |ctx| {
                handle_shortcuts_with(
                    ctx,
                    state,
                    settings_modal,
                    quick_switcher,
                    focus_search,
                    ChatFilterTab::All,
                    false,
                    tmp.path(),
                    cmds,
                );
            });
        };

        send_esc(&mut state, &mut settings_modal, &mut quick_switcher, &mut focus_search, &mut cmds);
        assert!(!state.organizer.replies_open);
        assert!(state.organizer.saved_open);
        assert!(state.staged_attachments_by_chat.contains_key("room"));

        send_esc(&mut state, &mut settings_modal, &mut quick_switcher, &mut focus_search, &mut cmds);
        assert!(!state.organizer.saved_open);
        assert!(state.staged_attachments_by_chat.contains_key("room"));
        assert!(state.chat_view_states["room"].reply_target_id.is_some());
    }

    #[test]
    fn format_timestamp_short_distinguishes_today_and_past() {
        let now_ms = Local::now().timestamp_millis();
        let today_str = format_timestamp_short(now_ms);
        assert_eq!(today_str.len(), 5);
        assert!(today_str.contains(':'), "expected HH:MM, got {today_str}");

        let three_days_ago_ms = now_ms - 3 * 24 * 60 * 60 * 1000;
        let past_str = format_timestamp_short(three_days_ago_ms);
        assert_eq!(past_str.len(), 5);
        assert!(past_str.contains('/'), "expected DD/MM, got {past_str}");

        assert_eq!(format_timestamp_short(0), "");
    }

    #[test]
    fn media_ready_patches_avatar_image_and_sticker_paths() {
        let mut state = UiState::default();
        state.apply_event(BackendEvent::ChatsLoaded(vec![ChatSummary {
            chat_mid: "u_mint".to_string(),
            name: "Mint".to_string(),
            chat_type: ChatType::User,
            avatar_url: Some("https://example.com/a.jpg".to_string()),
            avatar_local_path: None,
            last_message_preview: "hello".to_string(),
            last_message_at: 1_700_000_000_000,
            unread_count: 1,
            is_e2ee_enabled: true,
            is_muted: false,
            is_favorite: false,
        }]));

        state.apply_event(BackendEvent::MessagesLoaded {
            chat_mid: "u_mint".to_string(),
            messages: vec![
                ChatMessage {
                    id: "m_img".to_string(),
                    chat_mid: "u_mint".to_string(),
                    sender_mid: "u_mint".to_string(),
                    sender_name: Some("Mint".to_string()),
                    is_outgoing: false,
                    content: MessageContent::Image {
                        message_id: "obs_img_1".to_string(),
                        local_path: None,
                    },
                    created_at: 100,
                    is_e2ee: true,
                    reply_to_message_id: None,
                    is_unsent: false,
                    reactions: Vec::new(),
                },
                ChatMessage {
                    id: "m_stk".to_string(),
                    chat_mid: "u_mint".to_string(),
                    sender_mid: "u_mint".to_string(),
                    sender_name: Some("Mint".to_string()),
                    is_outgoing: false,
                    content: MessageContent::Sticker {
                        package_id: "446".to_string(),
                        sticker_id: "1988".to_string(),
                        local_path: None,
                    },
                    created_at: 200,
                    is_e2ee: true,
                    reply_to_message_id: None,
                    is_unsent: false,
                    reactions: Vec::new(),
                },
            ],
            prepend: false,
        });

        let avatar_path = PathBuf::from("/cache/avatars/u_mint.jpg");
        let img_path = PathBuf::from("/cache/images/obs_img_1.png");
        let stk_path = PathBuf::from("/cache/stickers/1988.png");

        state.apply_event(BackendEvent::MediaReady {
            key: "avatar:u_mint".to_string(),
            local_path: avatar_path.clone(),
        });
        state.apply_event(BackendEvent::MediaReady {
            key: "img:obs_img_1".to_string(),
            local_path: img_path.clone(),
        });
        state.apply_event(BackendEvent::MediaReady {
            key: "sticker:1988".to_string(),
            local_path: stk_path.clone(),
        });

        assert_eq!(state.chats[0].avatar_local_path, Some(avatar_path));
        assert_eq!(state.sticker_paths.get("1988"), Some(&stk_path));

        let msgs = &state.messages_by_chat["u_mint"];
        assert_eq!(
            msgs[0].content,
            MessageContent::Image {
                message_id: "obs_img_1".to_string(),
                local_path: Some(img_path),
            }
        );
        assert_eq!(
            msgs[1].content,
            MessageContent::Sticker {
                package_id: "446".to_string(),
                sticker_id: "1988".to_string(),
                local_path: Some(stk_path),
            }
        );
    }

    #[test]
    fn media_cache_cleared_resets_all_cached_paths_and_requested_keys() {
        let mut state = UiState::default();
        state.chats.push(ChatSummary {
            chat_mid: "c1".into(),
            name: "Alice".into(),
            chat_type: ChatType::User,
            avatar_url: Some("https://example.com/a.jpg".into()),
            avatar_local_path: Some(PathBuf::from("/cache/a.jpg")),
            last_message_preview: String::new(),
            last_message_at: 1,
            unread_count: 0,
            is_e2ee_enabled: false,
            is_muted: false,
            is_favorite: false,
        });
        let img = ChatMessage {
            id: "i1".into(),
            chat_mid: "c1".into(),
            sender_mid: "c1".into(),
            sender_name: None,
            is_outgoing: false,
            content: MessageContent::Image {
                message_id: "i1".into(),
                local_path: Some(PathBuf::from("/cache/i1.png")),
            },
            created_at: 1,
            is_e2ee: false,
            reply_to_message_id: None,
            is_unsent: false,
            reactions: vec![],
        };
        let vid = ChatMessage {
            id: "v1".into(),
            chat_mid: "c1".into(),
            sender_mid: "c1".into(),
            sender_name: None,
            is_outgoing: false,
            content: MessageContent::Video {
                message_id: "v1".into(),
                duration_ms: Some(1000),
                preview_local_path: Some(PathBuf::from("/cache/vprev_v1.jpg")),
                local_path: Some(PathBuf::from("/cache/v1.mp4")),
            },
            created_at: 2,
            is_e2ee: false,
            reply_to_message_id: None,
            is_unsent: false,
            reactions: vec![],
        };
        let file = ChatMessage {
            id: "f1".into(),
            chat_mid: "c1".into(),
            sender_mid: "c1".into(),
            sender_name: None,
            is_outgoing: false,
            content: MessageContent::File {
                message_id: "f1".into(),
                file_name: "a.pdf".into(),
                file_size: 10,
                local_path: Some(PathBuf::from("/cache/f1_a.pdf")),
            },
            created_at: 3,
            is_e2ee: false,
            reply_to_message_id: None,
            is_unsent: false,
            reactions: vec![],
        };
        state
            .messages_by_chat
            .insert("c1".into(), vec![img.clone(), vid, file.clone()]);
        state.contexts.insert("c1".into(), vec![img]);
        state.manager.browser.rows.push(file);
        state.manager.jobs.push((
            crate::domain::Attachment {
                id: "stale_dl".into(),
                kind: crate::domain::MediaKind::File,
                filename: Some("gone.pdf".into()),
            },
            crate::domain::DownloadState::Completed(PathBuf::from("/nonexistent/gone.pdf")),
        ));
        state.staged_attachments_by_chat.insert(
            "c1".into(),
            vec![StagedAttachment::Image(PathBuf::from("/nonexistent/shot.png"))],
        );
        state.preview_image.open(PathBuf::from("/nonexistent/preview.png"));
        state
            .sticker_paths
            .insert("1988".into(), PathBuf::from("/cache/1988.png"));
        state.prefetched_stickers.insert("1988".into());
        let mut vs = chat_view::ChatViewState::default();
        vs.requested_media_keys.insert("img:i1".into());
        state.chat_view_states.insert("c1".into(), vs);

        state.apply_event(BackendEvent::MediaCacheCleared { freed_bytes: 1234 });

        assert_eq!(state.chats[0].avatar_local_path, None);
        assert!(state.sticker_paths.is_empty());
        assert!(state.prefetched_stickers.is_empty());
        assert!(state.chat_view_states["c1"].requested_media_keys.is_empty());
        assert!(state.manager.jobs.is_empty());
        assert!(state.staged_attachments_by_chat.is_empty());
        assert!(state.preview_image.path.is_none());

        for msg in &state.messages_by_chat["c1"] {
            match &msg.content {
                MessageContent::Image { local_path, .. }
                | MessageContent::File { local_path, .. } => assert_eq!(*local_path, None),
                MessageContent::Video {
                    preview_local_path,
                    local_path,
                    ..
                } => {
                    assert_eq!(*preview_local_path, None);
                    assert_eq!(*local_path, None);
                }
                _ => {}
            }
        }
        match &state.contexts["c1"][0].content {
            MessageContent::Image { local_path, .. } => assert_eq!(*local_path, None),
            other => panic!("unexpected: {other:?}"),
        }
        match &state.manager.browser.rows[0].content {
            MessageContent::File { local_path, .. } => assert_eq!(*local_path, None),
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn message_received_deduplicates_and_maintains_chronological_order() {
        let mut state = UiState::default();

        let m2 = ChatMessage {
            id: "m2".to_string(),
            chat_mid: "u_mint".to_string(),
            sender_mid: "u_mint".to_string(),
            sender_name: None,
            is_outgoing: false,
            content: MessageContent::Text("second".to_string()),
            created_at: 2000,
            is_e2ee: true,
            reply_to_message_id: None,
            is_unsent: false,
            reactions: Vec::new(),
        };
        let m1 = ChatMessage {
            id: "m1".to_string(),
            chat_mid: "u_mint".to_string(),
            sender_mid: "u_mint".to_string(),
            sender_name: None,
            is_outgoing: false,
            content: MessageContent::Text("first".to_string()),
            created_at: 1000,
            is_e2ee: true,
            reply_to_message_id: None,
            is_unsent: false,
            reactions: Vec::new(),
        };
        let m2_updated = ChatMessage {
            content: MessageContent::Text("second-updated".to_string()),
            ..m2.clone()
        };

        state.apply_event(BackendEvent::MessageReceived(m2));
        state.apply_event(BackendEvent::MessageReceived(m1));
        state.apply_event(BackendEvent::MessageReceived(m2_updated));

        let msgs = &state.messages_by_chat["u_mint"];
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0].id, "m1");
        assert_eq!(msgs[1].id, "m2");
        assert_eq!(
            msgs[1].content,
            MessageContent::Text("second-updated".to_string())
        );
    }

    #[test]
    fn media_ready_patches_video_preview_and_rich_media_paths() {
        let mut state = UiState::default();
        state.apply_event(BackendEvent::MessagesLoaded {
            chat_mid: "u_mint".to_string(),
            messages: vec![
                ChatMessage {
                    id: "m_vid".to_string(),
                    chat_mid: "u_mint".to_string(),
                    sender_mid: "u_mint".to_string(),
                    sender_name: Some("Mint".to_string()),
                    is_outgoing: false,
                    content: MessageContent::Video {
                        message_id: "m_vid".to_string(),
                        duration_ms: Some(45_000),
                        preview_local_path: None,
                        local_path: None,
                    },
                    created_at: 100,
                    is_e2ee: true,
                    reply_to_message_id: None,
                    is_unsent: false,
                    reactions: Vec::new(),
                },
                ChatMessage {
                    id: "m_aud".to_string(),
                    chat_mid: "u_mint".to_string(),
                    sender_mid: "u_mint".to_string(),
                    sender_name: Some("Mint".to_string()),
                    is_outgoing: false,
                    content: MessageContent::Audio {
                        message_id: "m_aud".to_string(),
                        duration_ms: Some(12_000),
                        local_path: None,
                    },
                    created_at: 200,
                    is_e2ee: true,
                    reply_to_message_id: None,
                    is_unsent: false,
                    reactions: Vec::new(),
                },
                ChatMessage {
                    id: "m_file".to_string(),
                    chat_mid: "u_mint".to_string(),
                    sender_mid: "u_mint".to_string(),
                    sender_name: Some("Mint".to_string()),
                    is_outgoing: false,
                    content: MessageContent::File {
                        message_id: "m_file".to_string(),
                        file_name: "guide.pdf".to_string(),
                        file_size: 1024,
                        local_path: None,
                    },
                    created_at: 300,
                    is_e2ee: false,
                    reply_to_message_id: None,
                    is_unsent: false,
                    reactions: Vec::new(),
                },
            ],
            prepend: false,
        });

        let vprev = PathBuf::from("/cache/images/vprev_m_vid.png");
        let vid_file = PathBuf::from("/cache/files/m_vid.mp4");
        let aud_file = PathBuf::from("/cache/files/m_aud.m4a");
        let doc_file = PathBuf::from("/cache/files/m_file_guide.pdf");

        state.apply_event(BackendEvent::MediaReady {
            key: "vprev:m_vid".to_string(),
            local_path: vprev.clone(),
        });
        state.apply_event(BackendEvent::MediaReady {
            key: "media:m_vid".to_string(),
            local_path: vid_file.clone(),
        });
        state.apply_event(BackendEvent::MediaReady {
            key: "media:m_aud".to_string(),
            local_path: aud_file.clone(),
        });
        state.apply_event(BackendEvent::MediaReady {
            key: "media:m_file".to_string(),
            local_path: doc_file.clone(),
        });

        let msgs = &state.messages_by_chat["u_mint"];
        assert_eq!(
            msgs[0].content,
            MessageContent::Video {
                message_id: "m_vid".to_string(),
                duration_ms: Some(45_000),
                preview_local_path: Some(vprev),
                local_path: Some(vid_file),
            }
        );
        assert_eq!(
            msgs[1].content,
            MessageContent::Audio {
                message_id: "m_aud".to_string(),
                duration_ms: Some(12_000),
                local_path: Some(aud_file),
            }
        );
        assert_eq!(
            msgs[2].content,
            MessageContent::File {
                message_id: "m_file".to_string(),
                file_name: "guide.pdf".to_string(),
                file_size: 1024,
                local_path: Some(doc_file),
            }
        );
    }

    #[test]
    fn per_tab_staged_attachment_and_sticker_state_stay_isolated() {
        let mut state = UiState::default();
        assert!(state.tab_manager.open_or_focus("chat_a".to_string()));
        assert!(state.tab_manager.open_or_focus("chat_b".to_string()));

        // Switch to chat_a and populate its staged image + sticker picker state.
        assert!(state.tab_manager.open_or_focus("chat_a".to_string()));
        let img_a = StagedAttachment::Image(PathBuf::from("/tmp/photo_a.png"));
        state
            .staged_attachments_by_chat
            .insert("chat_a".to_string(), vec![img_a.clone()]);
        state
            .sticker_picker_open_by_chat
            .insert("chat_a".to_string());

        // Switching to chat_b preserves chat_a's state and keeps chat_b clean.
        assert!(state.tab_manager.open_or_focus("chat_b".to_string()));
        assert_eq!(state.active_chat_mid(), Some("chat_b"));
        assert!(!state.staged_attachments_by_chat.contains_key("chat_b"));
        assert!(!state.sticker_picker_open_by_chat.contains("chat_b"));

        let file_b = StagedAttachment::File(PathBuf::from("/tmp/report_b.pdf"));
        state
            .staged_attachments_by_chat
            .insert("chat_b".to_string(), vec![file_b.clone()]);

        // Switching back to chat_a restores its exact staged attachment and sticker picker state.
        assert!(state.tab_manager.open_or_focus("chat_a".to_string()));
        assert_eq!(
            state.staged_attachments_by_chat.get("chat_a"),
            Some(&vec![img_a])
        );
        assert!(state.sticker_picker_open_by_chat.contains("chat_a"));
        assert_eq!(
            state.staged_attachments_by_chat.get("chat_b"),
            Some(&vec![file_b])
        );
        assert!(!state.sticker_picker_open_by_chat.contains("chat_b"));

        // Logout clears tabs and per-tab composer state.
        state.apply_event(BackendEvent::AuthStateChanged(AuthState::LoggedOut));
        assert!(state.tab_manager.is_empty());
        assert!(state.staged_attachments_by_chat.is_empty());
        assert!(state.scroll_to_bottom_frames.is_empty());
        assert!(state.sticker_picker_open_by_chat.is_empty());
    }

    #[test]
    fn screenshot_captured_event_stages_image_for_target_tab_and_shows_info_toast() {
        let mut state = UiState::default();
        assert!(state.tab_manager.open_or_focus("chat_a".to_string()));
        assert!(state.tab_manager.open_or_focus("chat_b".to_string()));

        let shot_path = PathBuf::from("/tmp/line_nux/images/screenshot_12345_0.png");
        state.apply_event(BackendEvent::ScreenshotCaptured {
            chat_mid: "chat_a".to_string(),
            file_path: shot_path.clone(),
        });

        assert_eq!(
            state.staged_attachments_by_chat.get("chat_a"),
            Some(&vec![StagedAttachment::Image(shot_path)])
        );
        assert!(!state.staged_attachments_by_chat.contains_key("chat_b"));

        let (toast_msg, toast_kind, _) = state
            .toast
            .as_ref()
            .expect("expected info toast after screenshot capture");
        assert_eq!(*toast_kind, ToastKind::Info);
        assert!(toast_msg.contains("แคปหน้าจอแล้ว"));

        // Unsupported file extension should be ignored and not overwrite existing state.
        state.toast = None;
        state.apply_event(BackendEvent::ScreenshotCaptured {
            chat_mid: "chat_b".to_string(),
            file_path: PathBuf::from("/tmp/not_an_image.txt"),
        });
        assert!(!state.staged_attachments_by_chat.contains_key("chat_b"));
        assert!(state.toast.is_none());
    }

    #[test]
    fn outgoing_message_scrolls_bottom_and_unsupported_echo_never_clobbers_text() {
        let mut state = UiState::default();
        assert!(state.tab_manager.open_or_focus("u_mint".to_string()));

        let outgoing_text = ChatMessage {
            id: "msg_out_1".to_string(),
            chat_mid: "u_mint".to_string(),
            sender_mid: "u_me".to_string(),
            sender_name: Some("Me".to_string()),
            is_outgoing: true,
            content: MessageContent::Text("ส่งข้อความ E2EE สำเร็จ".to_string()),
            created_at: 5_000,
            is_e2ee: true,
            reply_to_message_id: None,
            is_unsent: false,
            reactions: Vec::new(),
        };
        state.apply_event(BackendEvent::MessageReceived(outgoing_text.clone()));

        assert_eq!(state.scroll_to_bottom_frames.get("u_mint"), Some(&4));

        // Incoming undecrypted echo with the same ID must NOT overwrite the outgoing text message.
        let unsupported_echo = ChatMessage {
            id: "msg_out_1".to_string(),
            chat_mid: "u_mint".to_string(),
            sender_mid: "u_me".to_string(),
            sender_name: None,
            is_outgoing: true,
            content: MessageContent::Unsupported("Encrypted message".to_string()),
            created_at: 5_000,
            is_e2ee: true,
            reply_to_message_id: None,
            is_unsent: false,
            reactions: Vec::new(),
        };
        state.apply_event(BackendEvent::MessageReceived(unsupported_echo));

        let msgs = &state.messages_by_chat["u_mint"];
        assert_eq!(msgs.len(), 1);
        assert_eq!(
            msgs[0].content,
            MessageContent::Text("ส่งข้อความ E2EE สำเร็จ".to_string())
        );

        // InfoToast event sets ToastKind::Info.
        state.apply_event(BackendEvent::InfoToast("กำลังส่งไฟล์...".to_string()));
        let (toast_msg, toast_kind, _) = state.toast.as_ref().expect("expected info toast");
        assert_eq!(toast_msg, "กำลังส่งไฟล์...");
        assert_eq!(*toast_kind, ToastKind::Info);

        // MediaReady for the newest image in the active chat bumps scroll_to_bottom_frames to >= 2.
        state.scroll_to_bottom_frames.clear();
        state.apply_event(BackendEvent::MessageReceived(ChatMessage {
            id: "img_latest".to_string(),
            chat_mid: "u_mint".to_string(),
            sender_mid: "u_me".to_string(),
            sender_name: Some("Me".to_string()),
            is_outgoing: false,
            content: MessageContent::Image {
                message_id: "img_latest".to_string(),
                local_path: None,
            },
            created_at: 6_000,
            is_e2ee: true,
            reply_to_message_id: None,
            is_unsent: false,
            reactions: Vec::new(),
        }));
        assert!(!state.scroll_to_bottom_frames.contains_key("u_mint"));

        state.apply_event(BackendEvent::MediaReady {
            key: "img:img_latest".to_string(),
            local_path: PathBuf::from("/tmp/img_latest.png"),
        });
        assert_eq!(state.scroll_to_bottom_frames.get("u_mint"), Some(&2));
    }

    #[test]
    fn sticker_packs_loaded_updates_packs_clamps_index_and_resets_on_logout() {
        let mut state = UiState::default();
        assert_eq!(state.sticker_packs.len(), 2);
        assert_eq!(state.selected_sticker_pack, 0);

        state.selected_sticker_pack = 5;
        let custom_packs = vec![
            StickerPack {
                package_id: "9001".to_string(),
                title: "My Owned Pack".to_string(),
                version: "3".to_string(),
                stkopt: Some("A".to_string()),
                sticker_ids: vec!["50001".to_string(), "50002".to_string()],
            },
            StickerPack {
                package_id: "1".to_string(),
                title: "Moon & James".to_string(),
                version: "100".to_string(),
                stkopt: None,
                sticker_ids: vec!["1".to_string()],
            },
        ];
        state.apply_event(BackendEvent::StickerPacksLoaded(custom_packs.clone()));
        assert_eq!(state.sticker_packs, custom_packs);
        assert_eq!(state.selected_sticker_pack, 1);

        // Empty list must not wipe existing sticker packs.
        state.apply_event(BackendEvent::StickerPacksLoaded(Vec::new()));
        assert_eq!(state.sticker_packs, custom_packs);

        // Logout resets back to default packs and index 0.
        state.apply_event(BackendEvent::AuthStateChanged(AuthState::LoggedOut));
        assert_eq!(state.sticker_packs, default_sticker_packs());
        assert_eq!(state.selected_sticker_pack, 0);
    }

    #[test]
    fn normalize_ime_commit_events_rewrites_commits_and_drops_bare_newlines() {
        let mut events = vec![
            egui::Event::Text("a".to_string()),
            egui::Event::Ime(egui::ImeEvent::Commit("ส".to_string())),
            egui::Event::Ime(egui::ImeEvent::Commit("\n".to_string())),
            egui::Event::Ime(egui::ImeEvent::Commit("\r".to_string())),
            egui::Event::Ime(egui::ImeEvent::Commit(String::new())),
            egui::Event::Ime(egui::ImeEvent::Preedit("ka".to_string())),
            egui::Event::Text("z".to_string()),
        ];

        normalize_ime_commit_events(&mut events);

        assert_eq!(
            events,
            vec![
                egui::Event::Text("a".to_string()),
                egui::Event::Ime(egui::ImeEvent::Disabled),
                egui::Event::Text("ส".to_string()),
                egui::Event::Ime(egui::ImeEvent::Disabled),
                egui::Event::Ime(egui::ImeEvent::Disabled),
                egui::Event::Ime(egui::ImeEvent::Disabled),
                egui::Event::Ime(egui::ImeEvent::Preedit("ka".to_string())),
                egui::Event::Text("z".to_string()),
            ]
        );
    }

    #[test]
    fn wayland_thai_continuous_ime_commits_insert_full_thai_sentence_in_text_edit() {
        let ctx = egui::Context::default();
        let editor_id = Id::new("wayland_thai_ime_test_editor");
        let mut draft = String::new();

        let run_frame = |ctx: &egui::Context,
                         draft: &mut String,
                         events: Vec<egui::Event>,
                         request_focus: bool| {
            let raw_input = egui::RawInput {
                events,
                ..Default::default()
            };
            let _ = ctx.run(raw_input, |ctx| {
                ctx.input_mut(|i| normalize_ime_commit_events(&mut i.events));
                CentralPanel::default().show(ctx, |ui| {
                    let resp = ui.add(
                        egui::TextEdit::multiline(draft)
                            .id(editor_id)
                            .desired_rows(2),
                    );
                    if request_focus {
                        resp.request_focus();
                    }
                });
            });
        };

        // Frame 1: render and focus TextEdit.
        run_frame(&ctx, &mut draft, Vec::new(), true);
        assert!(ctx.memory(|m| m.has_focus(editor_id)));

        // Frames 2..7: feed Wayland's exact event sequence for each Thai char in "สวัสดี".
        for ch in ["ส", "ว", "\u{0e31}", "ส", "ด", "\u{0e35}"] {
            run_frame(
                &ctx,
                &mut draft,
                vec![
                    egui::Event::Ime(egui::ImeEvent::Disabled),
                    egui::Event::Ime(egui::ImeEvent::Commit(ch.to_string())),
                    egui::Event::Ime(egui::ImeEvent::Disabled),
                ],
                false,
            );
        }
        assert_eq!(draft, "สวัสดี");

        // Frame 8: insert English text via Event::Text.
        run_frame(
            &ctx,
            &mut draft,
            vec![egui::Event::Text(" ok ".to_string())],
            false,
        );

        // Frames 9..12: feed Thai Wayland IME commits for "ครับ".
        for ch in ["ค", "ร", "\u{0e31}", "บ"] {
            run_frame(
                &ctx,
                &mut draft,
                vec![
                    egui::Event::Ime(egui::ImeEvent::Disabled),
                    egui::Event::Ime(egui::ImeEvent::Commit(ch.to_string())),
                    egui::Event::Ime(egui::ImeEvent::Disabled),
                ],
                false,
            );
        }
        assert_eq!(draft, "สวัสดี ok ครับ");

        // Frames 13..14: verify composing IME cleanly replaces preedit "ka" with "か".
        run_frame(
            &ctx,
            &mut draft,
            vec![
                egui::Event::Ime(egui::ImeEvent::Enabled),
                egui::Event::Ime(egui::ImeEvent::Preedit("ka".to_string())),
            ],
            false,
        );
        assert_eq!(draft, "สวัสดี ok ครับka");

        run_frame(
            &ctx,
            &mut draft,
            vec![
                egui::Event::Ime(egui::ImeEvent::Disabled),
                egui::Event::Ime(egui::ImeEvent::Commit("か".to_string())),
                egui::Event::Ime(egui::ImeEvent::Disabled),
            ],
            false,
        );
        assert_eq!(draft, "สวัสดี ok ครับか");
    }

    #[test]
    fn incoming_message_while_scrolled_up_increments_unread_without_forcing_scroll() {
        let mut state = UiState::default();
        assert!(state.tab_manager.open_or_focus("u_mint".to_string()));
        state.chat_view_states.insert(
            "u_mint".to_string(),
            ChatViewState {
                is_scrolled_up: true,
                ..Default::default()
            },
        );

        state.apply_event(BackendEvent::MessageReceived(ChatMessage {
            id: "in_1".to_string(),
            chat_mid: "u_mint".to_string(),
            sender_mid: "u_mint".to_string(),
            sender_name: Some("Mint".to_string()),
            is_outgoing: false,
            content: MessageContent::Text("มีข้อความใหม่".to_string()),
            created_at: 10_000,
            is_e2ee: true,
            reply_to_message_id: None,
            is_unsent: false,
            reactions: Vec::new(),
        }));

        assert!(!state.scroll_to_bottom_frames.contains_key("u_mint"));
        let vs = state.chat_view_states.get("u_mint").expect("view state");
        assert!(vs.is_scrolled_up);
        assert_eq!(vs.unread_while_scrolled_up, 1);

        // Sending an outgoing message forces scroll to bottom and resets scrolled-up state.
        state.apply_event(BackendEvent::MessageReceived(ChatMessage {
            id: "out_1".to_string(),
            chat_mid: "u_mint".to_string(),
            sender_mid: "u_me".to_string(),
            sender_name: Some("Me".to_string()),
            is_outgoing: true,
            content: MessageContent::Text("ตอบกลับ".to_string()),
            created_at: 11_000,
            is_e2ee: true,
            reply_to_message_id: None,
            is_unsent: false,
            reactions: Vec::new(),
        }));

        assert_eq!(state.scroll_to_bottom_frames.get("u_mint"), Some(&4));
        let vs = state.chat_view_states.get("u_mint").expect("view state");
        assert!(!vs.is_scrolled_up);
        assert_eq!(vs.unread_while_scrolled_up, 0);
    }

    #[test]
    fn compute_layout_mode_covers_all_desktop_resolutions() {
        assert_eq!(compute_layout_mode(760.0), LayoutMode::Compact);
        assert_eq!(compute_layout_mode(859.0), LayoutMode::Compact);
        assert_eq!(compute_layout_mode(860.0), LayoutMode::Medium);
        assert_eq!(compute_layout_mode(1024.0), LayoutMode::Medium);
        assert_eq!(compute_layout_mode(1100.0), LayoutMode::Large);
        assert_eq!(compute_layout_mode(1280.0), LayoutMode::Large);
        assert_eq!(compute_layout_mode(1366.0), LayoutMode::Large);
        assert_eq!(compute_layout_mode(1920.0), LayoutMode::Large);
        assert_eq!(compute_layout_mode(2560.0), LayoutMode::Large);
    }

    #[test]
    fn read_receipts_and_connection_state_update_and_reset_on_logout() {
        let mut state = UiState::default();
        assert_eq!(state.connection_state, ConnectionState::Connected);
        assert!(state.read_receipts_by_chat.is_empty());

        let receipt = ReadReceipt {
            chat_mid: "u_mint".to_string(),
            reader_mid: "u_mint".to_string(),
            last_read_message_id: "msg_1".to_string(),
            read_at: 1000,
        };
        state.apply_event(BackendEvent::ReadReceiptsUpdated {
            chat_mid: "u_mint".to_string(),
            receipts: vec![receipt.clone()],
        });
        assert_eq!(
            state.read_receipts_by_chat.get("u_mint"),
            Some(&vec![receipt])
        );

        state.apply_event(BackendEvent::ConnectionStateChanged(
            ConnectionState::Reconnecting { attempt: 2 },
        ));
        assert_eq!(
            state.connection_state,
            ConnectionState::Reconnecting { attempt: 2 }
        );

        state.apply_event(BackendEvent::AuthStateChanged(AuthState::LoggedOut));
        assert!(state.read_receipts_by_chat.is_empty());
        assert_eq!(state.connection_state, ConnectionState::Connected);
    }

    #[test]
    fn message_unsent_and_reactions_updated_mutate_and_survive_resync() {
        use crate::domain::{MessageReaction, ReactionKind};

        let mut state = UiState::default();
        let m1 = ChatMessage {
            id: "m1".to_string(),
            chat_mid: "u_mint".to_string(),
            sender_mid: "u_me".to_string(),
            sender_name: Some("Me".to_string()),
            is_outgoing: true,
            content: MessageContent::Text("สวัสดีครับ".to_string()),
            created_at: 1000,
            is_e2ee: true,
            reply_to_message_id: Some("m0".to_string()),
            is_unsent: false,
            reactions: Vec::new(),
        };
        state.apply_event(BackendEvent::MessageReceived(m1.clone()));

        let rx = vec![MessageReaction {
            reactor_mid: "u_mint".to_string(),
            kind: ReactionKind::Love,
        }];
        state.apply_event(BackendEvent::MessageReactionsUpdated {
            chat_mid: "u_mint".to_string(),
            message_id: "m1".to_string(),
            reactions: rx.clone(),
        });
        assert_eq!(state.messages_by_chat["u_mint"][0].reactions, rx);

        // Unsend marks is_unsent = true and clears reactions
        state.apply_event(BackendEvent::MessageUnsent {
            chat_mid: "u_mint".to_string(),
            message_id: "m1".to_string(),
        });
        assert!(state.messages_by_chat["u_mint"][0].is_unsent);
        assert!(state.messages_by_chat["u_mint"][0].reactions.is_empty());

        // Reloading stale message snapshot preserves is_unsent = true and reply_to_message_id
        let mut stale = m1;
        stale.reply_to_message_id = None;
        state.apply_event(BackendEvent::MessagesLoaded {
            chat_mid: "u_mint".to_string(),
            messages: vec![stale],
            prepend: false,
        });
        assert!(state.messages_by_chat["u_mint"][0].is_unsent);
        assert_eq!(
            state.messages_by_chat["u_mint"][0]
                .reply_to_message_id
                .as_deref(),
            Some("m0")
        );
    }

    #[test]
    fn format_window_title_adds_unread_badge_and_caps_at_99_plus() {
        assert_eq!(format_window_title(false, 0), "LINE_NUX");
        assert_eq!(format_window_title(false, 5), "(5) LINE_NUX");
        assert_eq!(format_window_title(false, 99), "(99) LINE_NUX");
        assert_eq!(format_window_title(false, 120), "(99+) LINE_NUX");
        assert_eq!(format_window_title(true, 0), "LINE_NUX (Mock Demo)");
        assert_eq!(format_window_title(true, 7), "(7) LINE_NUX (Mock Demo)");
        assert_eq!(format_window_title(true, 250), "(99+) LINE_NUX (Mock Demo)");
    }

    #[test]
    fn is_rect_near_viewport_checks_clip_margin_and_non_positive_fallback() {
        let clip = egui::Rect::from_min_max(egui::pos2(0.0, 200.0), egui::pos2(600.0, 800.0));

        // Inside viewport
        let inside = egui::Rect::from_min_size(egui::pos2(20.0, 300.0), egui::vec2(200.0, 150.0));
        assert!(is_rect_near_viewport(inside, clip, LAZY_IMAGE_PRELOAD_MARGIN_PX));

        // Above viewport but within 280px preload zone (y = 0..100, clip.min.y - 280 = -80)
        let above_near =
            egui::Rect::from_min_size(egui::pos2(20.0, 0.0), egui::vec2(200.0, 100.0));
        assert!(is_rect_near_viewport(
            above_near,
            clip,
            LAZY_IMAGE_PRELOAD_MARGIN_PX
        ));

        // Below viewport within 280px preload zone (y = 950..1050, clip.max.y + 280 = 1080)
        let below_near =
            egui::Rect::from_min_size(egui::pos2(20.0, 950.0), egui::vec2(200.0, 100.0));
        assert!(is_rect_near_viewport(
            below_near,
            clip,
            LAZY_IMAGE_PRELOAD_MARGIN_PX
        ));

        // Far above viewport (y = -400..-200) -> outside preload zone
        let far_above =
            egui::Rect::from_min_size(egui::pos2(20.0, -400.0), egui::vec2(200.0, 200.0));
        assert!(!is_rect_near_viewport(
            far_above,
            clip,
            LAZY_IMAGE_PRELOAD_MARGIN_PX
        ));

        // Far below viewport (y = 1200..1350) -> outside preload zone
        let far_below =
            egui::Rect::from_min_size(egui::pos2(20.0, 1200.0), egui::vec2(200.0, 150.0));
        assert!(!is_rect_near_viewport(
            far_below,
            clip,
            LAZY_IMAGE_PRELOAD_MARGIN_PX
        ));

        // Non-positive clip_rect fallback always returns true
        assert!(is_rect_near_viewport(
            far_below,
            egui::Rect::NOTHING,
            LAZY_IMAGE_PRELOAD_MARGIN_PX
        ));
    }

    #[test]
    fn message_received_preserves_existing_file_meta_against_empty_echo() {
        let mut state = UiState::default();
        let rich = ChatMessage {
            id: "f1".to_string(),
            chat_mid: "u_mint".to_string(),
            sender_mid: "u_mint".to_string(),
            sender_name: Some("Mint".to_string()),
            is_outgoing: false,
            content: MessageContent::File {
                message_id: "f1".to_string(),
                file_name: "contract.pdf".to_string(),
                file_size: 4096,
                local_path: None,
            },
            created_at: 1000,
            is_e2ee: true,
            reply_to_message_id: None,
            is_unsent: false,
            reactions: Vec::new(),
        };
        state.apply_event(BackendEvent::MessageReceived(rich.clone()));

        let echo = ChatMessage {
            content: MessageContent::File {
                message_id: "f1".to_string(),
                file_name: "   ".to_string(),
                file_size: 0,
                local_path: Some(PathBuf::from("/cache/f1.bin")),
            },
            ..rich
        };
        state.apply_event(BackendEvent::MessageReceived(echo));

        match &state.messages_by_chat["u_mint"][0].content {
            MessageContent::File {
                file_name,
                file_size,
                local_path,
                ..
            } => {
                assert_eq!(file_name, "contract.pdf");
                assert_eq!(*file_size, 4096);
                assert_eq!(local_path, &Some(PathBuf::from("/cache/f1.bin")));
            }
            other => panic!("unexpected content: {other:?}"),
        }
    }
}
