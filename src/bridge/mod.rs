mod automation;
mod isolation;
mod management;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use tokio::sync::{mpsc, Semaphore};
use tracing::{debug, warn};

use crate::config::AppPaths;
use crate::domain::{
    AuthState, BackendEvent, ChatMessage, ChatSummary, ChatType, DesktopNotificationConfig,
    MediaKind, MessageContent, NotificationSoundConfig, OutgoingAttachment, PendingText,
    UiCommand,
};
use crate::media::notify::{
    drain_clicked_notification_chats, init_desktop_notification_listener,
    send_desktop_notification, DesktopNotifier,
};
use crate::media::sound::NotificationSoundPlayer;
use crate::media::MediaCacheManager;
use crate::protocol::{LineBackend, ProtocolEvent};
use crate::storage::SqliteStore;

const OPEN_TABS_META_KEY: &str = "open_tabs_v1";

/// Number of newest messages in an opened chat whose images/stickers/video previews
/// are eagerly prefetched over the network; older messages load lazily on viewport scroll.
pub const LAZY_TAIL_PREFETCH_COUNT: usize = 8;

/// Return the trailing slice of up to `limit` newest messages eligible for eager network prefetch.
pub fn select_tail_for_prefetch(messages: &[ChatMessage], limit: usize) -> &[ChatMessage] {
    let start = messages.len().saturating_sub(limit);
    &messages[start..]
}

/// Thread-safe handle held by the `egui` UI thread to dispatch commands to the Tokio backend
/// and drain resulting events on repaint.
pub struct BridgeHandle {
    pub concealed: Arc<AtomicBool>,
    pub desktop_notifier: Arc<DesktopNotifier>,
    cmd_tx: mpsc::UnboundedSender<UiCommand>,
    evt_rx: std::sync::mpsc::Receiver<BackendEvent>,
}

impl BridgeHandle {
    /// Send a UI command to the async backend worker.
    pub fn send(&self, cmd: UiCommand) {
        if let Err(err) = self.cmd_tx.send(cmd) {
            warn!("Failed to send UiCommand to backend worker: {err}");
        }
    }

    /// Drain all pending backend events without blocking the UI thread.
    pub fn drain_events(&self) -> Vec<BackendEvent> {
        let mut events = Vec::new();
        while let Ok(evt) = self.evt_rx.try_recv() {
            events.push(evt);
        }
        events
    }
}

#[derive(Clone)]
struct WorkerCtx {
    concealed: Arc<AtomicBool>,
    retired: Arc<AtomicBool>,
    authenticating: Arc<AtomicBool>,
    authenticated: mpsc::UnboundedSender<(u64, crate::protocol::LoginProfile)>,
    login_gen: Arc<AtomicU64>,
    qr_login_task: Arc<StdMutex<Option<tokio::task::AbortHandle>>>,
    automation: automation::Automation,
    downloads: management::Downloads,
    cache_epoch: Arc<AtomicU64>,
    db_path: std::path::PathBuf,
    session: tokio::sync::watch::Sender<()>,
    backend: Arc<dyn LineBackend>,
    store: Arc<StdMutex<SqliteStore>>,
    media: MediaCacheManager,
    sound_player: Arc<NotificationSoundPlayer>,
    sound_config: Arc<StdMutex<NotificationSoundConfig>>,
    desktop_notifier: Arc<DesktopNotifier>,
    desktop_notify_config: Arc<StdMutex<DesktopNotificationConfig>>,
    window_focused: Arc<AtomicBool>,
    my_mid: Arc<StdMutex<Option<String>>>,
    active_chat_mid: Arc<StdMutex<Option<String>>>,
    chat_mutation_seq: Arc<AtomicU64>,
    local_chat_mutations: Arc<StdMutex<HashMap<String, u64>>>,
    avatar_download_sem: Arc<Semaphore>,
    media_download_sem: Arc<Semaphore>,
    refresh_in_flight: Arc<AtomicBool>,
    evt_tx: std::sync::mpsc::Sender<BackendEvent>,
    repaint: Arc<dyn Fn() + Send + Sync>,
    incoming_tx: mpsc::UnboundedSender<ProtocolEvent>,
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

impl WorkerCtx {
    async fn restore_composer(&self, account: String) {
        let owner = account.clone();
        match self
            .with_store(move |s| Ok((s.chat_tools(&owner)?, s.saved_messages(&owner)?)))
            .await
        {
            Ok((tools, saved)) => {
                self.emit(BackendEvent::ChatToolsLoaded(tools));
                self.emit(BackendEvent::SavedMessagesLoaded(saved));
            }
            Err(err) => self.emit(BackendEvent::ErrorToast(format!(
                "โหลดเครื่องมือแชตไม่ได้ {err}"
            ))),
        }
        match self
            .with_store(move |s| Ok((s.drafts(&account)?, s.recover_outbox(&account)?)))
            .await
        {
            Ok((drafts, pending)) => {
                self.emit(BackendEvent::DraftsLoaded(drafts));
                for item in pending {
                    self.emit(BackendEvent::OutboxUpdated(item));
                }
            }
            Err(err) => self.emit(BackendEvent::ErrorToast(format!("โหลดข้อความร่างไม่ได้ {err}"))),
        }
    }

    fn send_pending(&self, account: String, mut item: PendingText) {
        self.emit(BackendEvent::OutboxUpdated(item.clone()));
        let worker = self.clone();
        let mut session = self.session.subscribe();
        tokio::spawn(async move {
            let id = item.id;
            let result = tokio::select! {
                biased;
                _ = session.changed() => return,
                result = worker.backend.send_text(&item.chat_mid,&item.text,item.reply_to_message_id.as_deref()) => result,
            };
            if worker.my_mid().as_ref() != Some(&account) {
                return;
            }
            match result {
                Ok(msg) => {
                    let copy = msg.clone();
                    let saved = worker
                        .with_store(move |s| {
                            // A confirmed delivery must not become retryable if history caching fails.
                            if s.remove_text(&account, id, true)? {
                                s.upsert_message(&copy)?;
                            }
                            Ok(())
                        })
                        .await;
                    if let Err(err) = saved {
                        worker.emit(BackendEvent::ErrorToast(format!(
                            "ส่งแล้ว แต่บันทึกผลไม่ได้ {err}"
                        )));
                    }
                    worker.emit(BackendEvent::OutboxRemoved(id));
                    worker.emit(BackendEvent::MessageReceived(msg));
                    worker.emit_cached_chats().await;
                }
                Err(err) => {
                    if let Err(e) = worker
                        .with_store(move |s| s.release_text(&account, id))
                        .await
                    {
                        worker.emit(BackendEvent::ErrorToast(format!("บันทึกสถานะไม่ได้ {e}")));
                        return;
                    }
                    item.sending = false;
                    worker.emit(BackendEvent::OutboxUpdated(item));
                    worker.emit(BackendEvent::ErrorToast(format!("ยืนยันการส่งไม่ได้ {err}")));
                }
            }
        });
    }

    fn set_my_mid(&self, mid: Option<String>) {
        let mut guard = match self.my_mid.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        *guard = mid;
    }

    fn my_mid(&self) -> Option<String> {
        let guard = match self.my_mid.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.clone()
    }

    fn set_active_chat_mid(&self, mid: Option<String>) {
        let mut guard = match self.active_chat_mid.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        *guard = mid;
    }

    fn current_active_chat_mid(&self) -> Option<String> {
        let guard = match self.active_chat_mid.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.clone()
    }

    fn record_chat_mutation(&self, chat_mid: &str) {
        if chat_mid.trim().is_empty() {
            return;
        }
        let seq = self.chat_mutation_seq.fetch_add(1, Ordering::AcqRel) + 1;
        let mut guard = match self.local_chat_mutations.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.insert(chat_mid.to_string(), seq);
    }

    fn mutated_chats_since(&self, since_seq: u64) -> HashSet<String> {
        let guard = match self.local_chat_mutations.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard
            .iter()
            .filter(|&(_, &seq)| seq > since_seq)
            .map(|(mid, _)| mid.clone())
            .collect()
    }

    fn abort_auth_task(&self) {
        let prev = {
            let mut guard = match self.qr_login_task.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            guard.take()
        };
        if let Some(handle) = prev {
            handle.abort();
        }
    }

    fn set_auth_task(&self, handle: tokio::task::AbortHandle) {
        let prev = {
            let mut guard = match self.qr_login_task.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            guard.replace(handle)
        };
        if let Some(old) = prev {
            old.abort();
        }
    }
    fn emit(&self, event: BackendEvent) {
        if !self.retired.load(Ordering::Acquire) && self.evt_tx.send(event).is_ok() {
            (self.repaint)();
        }
    }

    async fn with_store<F, T>(&self, f: F) -> Result<T>
    where
        F: FnOnce(&mut SqliteStore) -> Result<T> + Send + 'static,
        T: Send + 'static,
    {
        let retired = self.retired.clone();
        let store = Arc::clone(&self.store);
        tokio::task::spawn_blocking(move || {
            let mut guard = match store.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            anyhow::ensure!(!retired.load(Ordering::Acquire), "session ended");
            f(&mut guard)
        })
        .await
        .context("SQLite worker task panicked")?
    }

    async fn emit_cached_chats(&self) {
        match self.with_store(|s| s.list_chats()).await {
            Ok(chats) => self.emit(BackendEvent::ChatsLoaded(chats)),
            Err(err) => warn!("Failed to list cached chats: {err}"),
        }
    }

    async fn emit_saved_tabs(&self) {
        match self.with_store(|s| s.get_meta(OPEN_TABS_META_KEY)).await {
            Ok(Some(json)) if !json.trim().is_empty() => {
                self.emit(BackendEvent::OpenTabsRestored { json });
            }
            Ok(_) => {}
            Err(err) => warn!("Failed to read saved open tabs: {err}"),
        }
    }

    fn spawn_refresh_sticker_packs(&self) {
        let worker = self.clone();
        let mut session = self.session.subscribe();
        tokio::spawn(async move {
            let result = tokio::select! {
                biased;
                _ = session.changed() => return,
                res = worker.backend.fetch_owned_sticker_packs() => res,
            };
            if session.has_changed().unwrap_or(true) {
                return;
            }
            match result {
                Ok(packs) => {
                    worker.emit(BackendEvent::StickerPacksLoaded(packs));
                }
                Err(err) => {
                    warn!("Failed to fetch owned sticker packs: {err:#}");
                }
            }
        });
    }

    fn spawn_mark_chat_read(&self, chat_mid: String, last_message_id: String) {
        if chat_mid.trim().is_empty() || last_message_id.trim().is_empty() {
            return;
        }
        let backend = Arc::clone(&self.backend);
        let mut session = self.session.subscribe();
        tokio::spawn(async move {
            let result = tokio::select! {
                biased;
                _ = session.changed() => return,
                res = backend.mark_chat_read(&chat_mid, &last_message_id) => res,
            };
            if let Err(err) = result {
                debug!("mark_chat_read({chat_mid}, {last_message_id}) failed: {err}");
            }
        });
    }

    fn spawn_fetch_read_range(&self, chat_mid: String) {
        if chat_mid.trim().is_empty() {
            return;
        }
        let worker = self.clone();
        let mut session = self.session.subscribe();
        tokio::spawn(async move {
            let result = tokio::select! {
                biased;
                _ = session.changed() => return,
                res = worker.backend.fetch_read_range(&chat_mid) => res,
            };
            if session.has_changed().unwrap_or(true) {
                return;
            }
            match result {
                Ok(receipts) => {
                    if !receipts.is_empty() {
                        let to_save = receipts.clone();
                        if let Err(err) = worker
                            .with_store(move |s| s.upsert_read_receipts(&to_save))
                            .await
                        {
                            warn!("Failed to persist read receipts for {chat_mid}: {err}");
                        }
                    }
                    if session.has_changed().unwrap_or(true) {
                        return;
                    }
                    let mid_for_list = chat_mid.clone();
                    match worker
                        .with_store(move |s| s.list_read_receipts(&mid_for_list))
                        .await
                    {
                        Ok(all_receipts) => {
                            if session.has_changed().unwrap_or(true) {
                                return;
                            }
                            worker.emit(BackendEvent::ReadReceiptsUpdated {
                                chat_mid,
                                receipts: all_receipts,
                            });
                        }
                        Err(err) => {
                            warn!("Failed to list persisted read receipts for {chat_mid}: {err}");
                        }
                    }
                }
                Err(err) => {
                    debug!("fetch_read_range({chat_mid}) failed: {err}");
                }
            }
        });
    }

    fn spawn_fetch_announcements(&self, chat_mid: String) {
        if chat_mid.trim().is_empty() {
            return;
        }
        let worker = self.clone();
        let mut session = self.session.subscribe();
        tokio::spawn(async move {
            let result = tokio::select! {
                biased;
                _ = session.changed() => return,
                res = worker.backend.fetch_announcements(&chat_mid) => res,
            };
            if session.has_changed().unwrap_or(true) {
                return;
            }
            match result {
                Ok(announcements) => {
                    worker.emit(BackendEvent::AnnouncementsLoaded {
                        chat_mid,
                        announcements,
                    });
                }
                Err(err) => {
                    debug!("fetch_announcements({chat_mid}) failed: {err}");
                }
            }
        });
    }

    fn spawn_refresh_chats(&self) {
        if self
            .refresh_in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            debug!("Skipping overlapping chat list refresh (already in flight)");
            return;
        }
        let worker = self.clone();
        let mut session = self.session.subscribe();
        tokio::spawn(async move {
            let _guard = ResetFlagGuard(Arc::clone(&worker.refresh_in_flight));
            let start_seq = worker.chat_mutation_seq.load(Ordering::Acquire);
            let result = tokio::select! {
                biased;
                _ = session.changed() => return,
                res = worker.backend.fetch_chats_with_status() => res,
            };
            if session.has_changed().unwrap_or(true) {
                return;
            }
            match result {
                Ok(report) => {
                    let mutated_after_start = worker.mutated_chats_since(start_seq);
                    let active_visible = if worker.window_focused.load(Ordering::Relaxed)
                        && !worker.concealed.load(Ordering::Acquire)
                    {
                        worker.current_active_chat_mid()
                    } else {
                        None
                    };
                    let crate::protocol::ChatSyncReport {
                        mut chats,
                        friends_ok,
                        groups_ok,
                        boxes_ok,
                    } = report;
                    if let Err(err) = worker
                        .with_store(move |s| {
                            let existing_by_mid: HashMap<String, ChatSummary> = s
                                .list_chats()?
                                .into_iter()
                                .map(|c| (c.chat_mid.clone(), c))
                                .collect();
                            for chat in &mut chats {
                                if let Some(existing) = existing_by_mid.get(&chat.chat_mid) {
                                    if !boxes_ok {
                                        chat.unread_count = existing.unread_count;
                                    }
                                    if (chat.chat_type == ChatType::User && !friends_ok)
                                        || (chat.chat_type != ChatType::User && !groups_ok)
                                    {
                                        chat.is_muted = existing.is_muted;
                                        chat.is_favorite = existing.is_favorite;
                                    }
                                    if mutated_after_start.contains(&chat.chat_mid) {
                                        chat.unread_count = existing.unread_count;
                                        chat.is_muted = existing.is_muted;
                                        chat.is_favorite = existing.is_favorite;
                                    }
                                }
                                if active_visible.as_deref() == Some(chat.chat_mid.as_str()) {
                                    chat.unread_count = 0;
                                }
                            }
                            s.upsert_chats(&chats)
                        })
                        .await
                    {
                        worker.emit(BackendEvent::ErrorToast(format!(
                            "Failed to save chats locally: {err}"
                        )));
                        return;
                    }
                    if session.has_changed().unwrap_or(true) {
                        return;
                    }

                    match worker.with_store(|s| s.list_chats()).await {
                        Ok(updated) => {
                            if session.has_changed().unwrap_or(true) {
                                return;
                            }
                            worker.spawn_avatar_downloads(&updated);
                            worker.emit(BackendEvent::ChatsLoaded(updated));
                        }
                        Err(err) => {
                            worker.emit(BackendEvent::ErrorToast(format!(
                                "Failed to read updated chats: {err}"
                            )));
                        }
                    }
                }
                Err(err) => {
                    worker.emit(BackendEvent::ErrorToast(format!(
                        "Failed to refresh chats: {err}"
                    )));
                }
            }
        });
    }

    fn spawn_avatar_downloads(&self, chats: &[ChatSummary]) {
        for chat in chats {
            if chat.avatar_local_path.is_some() {
                continue;
            }
            let Some(url) = chat.avatar_url.clone() else {
                continue;
            };
            let key = format!("avatar:{}", chat.chat_mid);
            if !self.media.try_claim(&key) {
                continue;
            }
            let ctx = self.clone();
            let chat_mid = chat.chat_mid.clone();
            let epoch = self.cache_epoch.load(Ordering::Acquire);
            let mut session = self.session.subscribe();
            tokio::spawn(async move {
                let _guard = ClaimGuard::new(ctx.media.clone(), key.clone());
                let Ok(_permit) = ctx.avatar_download_sem.acquire().await else {
                    return;
                };
                if session.has_changed().unwrap_or(true)
                    || ctx.cache_epoch.load(Ordering::Acquire) != epoch
                {
                    return;
                }
                let result = tokio::select! {
                    biased;
                    _ = session.changed() => return,
                    res = ctx.media.ensure_avatar(&chat_mid, &url) => res,
                };
                if session.has_changed().unwrap_or(true)
                    || ctx.cache_epoch.load(Ordering::Acquire) != epoch
                {
                    return;
                }
                match result {
                    Ok(local_path) => {
                        let mid_clone = chat_mid.clone();
                        let path_clone = local_path.clone();
                        if let Err(err) = ctx
                            .with_store(move |s| s.update_avatar_local_path(&mid_clone, &path_clone))
                            .await
                        {
                            warn!("Failed to persist avatar path for {chat_mid}: {err}");
                        }
                        if session.has_changed().unwrap_or(true)
                            || ctx.cache_epoch.load(Ordering::Acquire) != epoch
                        {
                            return;
                        }
                        ctx.emit(BackendEvent::MediaReady { key, local_path });
                    }
                    Err(err) => {
                        warn!("Failed to download avatar for {chat_mid}: {err}");
                    }
                }
            });
        }
    }

    // History and live echoes may refer to the original upload, which can move
    // or disappear. Prefer the copy made for this account after a successful send.
    fn restore_sent_image_path(&self, msg: &mut ChatMessage) {
        if msg.is_unsent {
            return;
        }
        match &mut msg.content {
            MessageContent::Image {
                message_id,
                local_path,
            } => {
                if local_path.as_ref().is_some_and(|path| !path.is_file()) {
                    *local_path = None;
                }
                if msg.is_outgoing {
                    let media_id = if message_id.is_empty() {
                        msg.id.as_str()
                    } else {
                        message_id.as_str()
                    };
                    if !media_id.is_empty() {
                        if let Some(cached) = self.media.existing_image_path(media_id) {
                            *local_path = Some(cached);
                        }
                    }
                }
            }
            MessageContent::File {
                message_id,
                file_name,
                local_path,
                ..
            } => {
                if local_path.as_ref().is_some_and(|path| !path.is_file()) {
                    *local_path = None;
                }
                if msg.is_outgoing {
                    let media_id = if message_id.is_empty() {
                        msg.id.as_str()
                    } else {
                        message_id.as_str()
                    };
                    if !media_id.is_empty() {
                        let name_opt = (!file_name.trim().is_empty()).then_some(file_name.as_str());
                        if let Some(cached) =
                            self.media
                                .existing_media_file_path(media_id, MediaKind::File, name_opt)
                        {
                            *local_path = Some(cached);
                        }
                    }
                }
            }
            MessageContent::Video {
                local_path,
                preview_local_path,
                ..
            } => {
                if local_path.as_ref().is_some_and(|path| !path.is_file()) {
                    *local_path = None;
                }
                if preview_local_path
                    .as_ref()
                    .is_some_and(|path| !path.is_file())
                {
                    *preview_local_path = None;
                }
            }
            MessageContent::Audio { local_path, .. }
                if local_path.as_ref().is_some_and(|path| !path.is_file()) =>
            {
                *local_path = None;
            }
            _ => {}
        }
    }

    async fn persist_raw_media_metas(&self, messages: &[ChatMessage]) {
        let mut entries: Vec<(String, String)> = Vec::new();
        for msg in messages {
            if msg.is_unsent {
                continue;
            }
            let media_id = match &msg.content {
                MessageContent::Image { message_id, .. }
                | MessageContent::Video { message_id, .. }
                | MessageContent::Audio { message_id, .. }
                | MessageContent::File { message_id, .. } => {
                    if message_id.is_empty() {
                        msg.id.as_str()
                    } else {
                        message_id.as_str()
                    }
                }
                _ => continue,
            };
            if media_id.trim().is_empty() {
                continue;
            }
            if let Some(raw_json) = self.backend.export_raw_media_meta(media_id).await {
                if !raw_json.trim().is_empty() {
                    entries.push((media_id.to_string(), raw_json));
                }
            }
        }
        if entries.is_empty() {
            return;
        }
        if let Err(err) = self
            .with_store(move |s| {
                for (id, raw_json) in &entries {
                    s.upsert_raw_media_meta(id, raw_json)?;
                }
                Ok(())
            })
            .await
        {
            warn!("Failed to persist raw media metadata in SQLite: {err}");
        }
    }

    async fn hydrate_raw_media_meta(&self, message_id: &str) -> Result<()> {
        if message_id.trim().is_empty() {
            return Ok(());
        }
        let id = message_id.to_string();
        let (raw_opt, is_e2ee) = self
            .with_store(move |s| {
                let raw = s.get_raw_media_meta(&id)?;
                let e2ee = s.get_message_by_id(&id)?.is_some_and(|m| m.is_e2ee);
                Ok((raw, e2ee))
            })
            .await
            .unwrap_or((None, false));

        if let Some(raw_json) = raw_opt {
            if let Err(err) = self
                .backend
                .import_raw_media_meta(message_id, &raw_json)
                .await
            {
                warn!("Failed to import persisted raw media metadata for {message_id}: {err}");
            }
        }

        if is_e2ee
            && self.backend.requires_raw_media_meta_for_e2ee()
            && self.backend.export_raw_media_meta(message_id).await.is_none()
        {
            anyhow::bail!("ไม่พบข้อมูลคีย์ E2EE สำหรับดาวน์โหลดสื่อรายการนี้");
        }
        Ok(())
    }

    fn hydrate_cached_media_paths_from_disk(&self, messages: &[ChatMessage]) {
        if messages.is_empty() {
            return;
        }
        let worker = self.clone();
        let messages_owned = messages.to_vec();
        let epoch = self.cache_epoch.load(Ordering::Acquire);
        let session = self.session.subscribe();
        tokio::spawn(async move {
            let media = worker.media.clone();
            let Ok((img_updates, vprev_updates, sticker_updates, media_updates)) =
                tokio::task::spawn_blocking(move || {
                    let mut img_updates: Vec<(String, String, std::path::PathBuf)> = Vec::new();
                    let mut vprev_updates: Vec<(String, String, std::path::PathBuf)> = Vec::new();
                    let mut sticker_updates: Vec<(String, String, std::path::PathBuf)> = Vec::new();
                    let mut media_updates: Vec<(String, String, std::path::PathBuf)> = Vec::new();

                    for msg in &messages_owned {
                        if msg.is_unsent {
                            continue;
                        }
                        match &msg.content {
                            MessageContent::Image {
                                message_id,
                                local_path: None,
                            } => {
                                let media_id = if message_id.is_empty() {
                                    msg.id.as_str()
                                } else {
                                    message_id.as_str()
                                };
                                if !media_id.is_empty() {
                                    if let Some(path) = media.existing_image_path(media_id) {
                                        img_updates.push((
                                            msg.id.clone(),
                                            format!("img:{media_id}"),
                                            path,
                                        ));
                                    }
                                }
                            }
                            MessageContent::Video {
                                message_id,
                                preview_local_path,
                                local_path,
                                ..
                            } => {
                                let media_id = if message_id.is_empty() {
                                    msg.id.as_str()
                                } else {
                                    message_id.as_str()
                                };
                                if !media_id.is_empty() {
                                    if preview_local_path.is_none() {
                                        if let Some(path) =
                                            media.existing_video_preview_path(media_id)
                                        {
                                            vprev_updates.push((
                                                msg.id.clone(),
                                                format!("vprev:{media_id}"),
                                                path,
                                            ));
                                        }
                                    }
                                    if local_path.is_none() {
                                        if let Some(path) = media.existing_media_file_path(
                                            media_id,
                                            MediaKind::Video,
                                            None,
                                        ) {
                                            media_updates.push((
                                                msg.id.clone(),
                                                format!("media:{media_id}"),
                                                path,
                                            ));
                                        }
                                    }
                                }
                            }
                            MessageContent::Audio {
                                message_id,
                                local_path: None,
                                ..
                            } => {
                                let media_id = if message_id.is_empty() {
                                    msg.id.as_str()
                                } else {
                                    message_id.as_str()
                                };
                                if !media_id.is_empty() {
                                    if let Some(path) = media.existing_media_file_path(
                                        media_id,
                                        MediaKind::Audio,
                                        None,
                                    ) {
                                        media_updates.push((
                                            msg.id.clone(),
                                            format!("media:{media_id}"),
                                            path,
                                        ));
                                    }
                                }
                            }
                            MessageContent::File {
                                message_id,
                                file_name,
                                local_path: None,
                                ..
                            } => {
                                let media_id = if message_id.is_empty() {
                                    msg.id.as_str()
                                } else {
                                    message_id.as_str()
                                };
                                if !media_id.is_empty() {
                                    let name_opt =
                                        (!file_name.trim().is_empty()).then_some(file_name.as_str());
                                    if let Some(path) = media.existing_media_file_path(
                                        media_id,
                                        MediaKind::File,
                                        name_opt,
                                    ) {
                                        media_updates.push((
                                            msg.id.clone(),
                                            format!("media:{media_id}"),
                                            path,
                                        ));
                                    }
                                }
                            }
                            MessageContent::Sticker {
                                sticker_id,
                                local_path: None,
                                ..
                            } if !sticker_id.is_empty() => {
                                if let Some(path) = media.existing_sticker_path(sticker_id) {
                                    sticker_updates.push((
                                        msg.id.clone(),
                                        format!("sticker:{sticker_id}"),
                                        path,
                                    ));
                                }
                            }
                            _ => {}
                        }
                    }
                    (img_updates, vprev_updates, sticker_updates, media_updates)
                })
                .await
            else {
                return;
            };

            if (img_updates.is_empty()
                && vprev_updates.is_empty()
                && sticker_updates.is_empty()
                && media_updates.is_empty())
                || session.has_changed().unwrap_or(true)
                || worker.cache_epoch.load(Ordering::Acquire) != epoch
            {
                return;
            }

            let db_imgs: Vec<(String, std::path::PathBuf)> = img_updates
                .iter()
                .map(|(id, _, p)| (id.clone(), p.clone()))
                .collect();
            let db_vprevs: Vec<(String, std::path::PathBuf)> = vprev_updates
                .iter()
                .map(|(id, _, p)| (id.clone(), p.clone()))
                .collect();
            let db_stickers: Vec<(String, std::path::PathBuf)> = sticker_updates
                .iter()
                .map(|(id, _, p)| (id.clone(), p.clone()))
                .collect();
            let db_media: Vec<(String, std::path::PathBuf)> = media_updates
                .iter()
                .map(|(id, _, p)| (id.clone(), p.clone()))
                .collect();

            if let Err(err) = worker
                .with_store(move |s| {
                    for (id, p) in &db_imgs {
                        s.update_media_local_path(id, p)?;
                    }
                    for (id, p) in &db_vprevs {
                        s.update_video_preview_path(id, p)?;
                    }
                    for (id, p) in &db_stickers {
                        s.update_media_local_path(id, p)?;
                    }
                    for (id, p) in &db_media {
                        s.update_media_local_path(id, p)?;
                    }
                    Ok(())
                })
                .await
            {
                warn!("Failed to hydrate disk-cached media paths in SQLite: {err}");
            }

            if session.has_changed().unwrap_or(true)
                || worker.cache_epoch.load(Ordering::Acquire) != epoch
            {
                return;
            }

            for (_, key, local_path) in img_updates
                .into_iter()
                .chain(vprev_updates)
                .chain(sticker_updates)
                .chain(media_updates)
            {
                worker.emit(BackendEvent::MediaReady { key, local_path });
            }
        });
    }

    fn spawn_media_downloads_for_messages(&self, messages: &[ChatMessage]) {
        for msg in messages {
            self.spawn_media_download_for_message(msg);
        }
    }

    fn spawn_media_download_for_message(&self, msg: &ChatMessage) {
        if msg.is_unsent {
            return;
        }
        match &msg.content {
            MessageContent::Image {
                message_id,
                local_path: None,
            } => {
                let msg_id = if message_id.is_empty() {
                    msg.id.clone()
                } else {
                    message_id.clone()
                };
                if msg_id.is_empty() {
                    return;
                }
                let key = format!("img:{msg_id}");
                if !self.media.try_claim(&key) {
                    return;
                }
                let ctx = self.clone();
                let db_msg_id = msg.id.clone();
                let epoch = self.cache_epoch.load(Ordering::Acquire);
                let mut session = self.session.subscribe();
                tokio::spawn(async move {
                    let _guard = ClaimGuard::new(ctx.media.clone(), key.clone());
                    let path_res = if let Some(existing) = ctx.media.existing_image_path(&msg_id) {
                        Ok(existing)
                    } else {
                        let Ok(_permit) = ctx.media_download_sem.acquire().await else {
                            return;
                        };
                        if session.has_changed().unwrap_or(true)
                            || ctx.cache_epoch.load(Ordering::Acquire) != epoch
                        {
                            return;
                        }
                        let hydrate_res = tokio::select! {
                            biased;
                            _ = session.changed() => return,
                            res = ctx.hydrate_raw_media_meta(&msg_id) => res,
                        };
                        if let Err(err) = hydrate_res {
                            Err(err)
                        } else {
                            let dl_res = tokio::select! {
                                biased;
                                _ = session.changed() => return,
                                res = ctx.backend.download_image(&msg_id) => res,
                            };
                            match dl_res {
                                Ok(bytes) => {
                                    if session.has_changed().unwrap_or(true)
                                        || ctx.cache_epoch.load(Ordering::Acquire) != epoch
                                    {
                                        return;
                                    }
                                    ctx.media.save_image_bytes(&msg_id, &bytes).await
                                }
                                Err(err) => Err(err),
                            }
                        }
                    };

                    if session.has_changed().unwrap_or(true)
                        || ctx.cache_epoch.load(Ordering::Acquire) != epoch
                    {
                        return;
                    }
                    match path_res {
                        Ok(local_path) => {
                            let id_clone = db_msg_id.clone();
                            let path_clone = local_path.clone();
                            if let Err(err) = ctx
                                .with_store(move |s| s.update_media_local_path(&id_clone, &path_clone))
                                .await
                            {
                                warn!("Failed to persist image path for {db_msg_id}: {err}");
                            }
                            if session.has_changed().unwrap_or(true)
                                || ctx.cache_epoch.load(Ordering::Acquire) != epoch
                            {
                                return;
                            }
                            ctx.emit(BackendEvent::MediaReady { key, local_path });
                        }
                        Err(err) => {
                            warn!("Failed to download image {msg_id}: {err}");
                        }
                    }
                });
            }
            MessageContent::Sticker {
                sticker_id,
                local_path: None,
                ..
            } => {
                if sticker_id.is_empty() {
                    return;
                }
                let key = format!("sticker:{sticker_id}");
                if !self.media.try_claim(&key) {
                    return;
                }
                let ctx = self.clone();
                let sticker_id_owned = sticker_id.clone();
                let db_msg_id = msg.id.clone();
                let epoch = self.cache_epoch.load(Ordering::Acquire);
                let mut session = self.session.subscribe();
                tokio::spawn(async move {
                    let _guard = ClaimGuard::new(ctx.media.clone(), key.clone());
                    let path_res =
                        if let Some(existing) = ctx.media.existing_sticker_path(&sticker_id_owned) {
                            Ok(existing)
                        } else {
                            let Ok(_permit) = ctx.media_download_sem.acquire().await else {
                                return;
                            };
                            if session.has_changed().unwrap_or(true)
                                || ctx.cache_epoch.load(Ordering::Acquire) != epoch
                            {
                                return;
                            }
                            tokio::select! {
                                biased;
                                _ = session.changed() => return,
                                res = ctx.media.ensure_sticker(&sticker_id_owned) => res,
                            }
                        };
                    if session.has_changed().unwrap_or(true)
                        || ctx.cache_epoch.load(Ordering::Acquire) != epoch
                    {
                        return;
                    }
                    match path_res {
                        Ok(local_path) => {
                            let id_clone = db_msg_id.clone();
                            let path_clone = local_path.clone();
                            if let Err(err) = ctx
                                .with_store(move |s| s.update_media_local_path(&id_clone, &path_clone))
                                .await
                            {
                                warn!("Failed to persist sticker path for {db_msg_id}: {err}");
                            }
                            if session.has_changed().unwrap_or(true)
                                || ctx.cache_epoch.load(Ordering::Acquire) != epoch
                            {
                                return;
                            }
                            ctx.emit(BackendEvent::MediaReady { key, local_path });
                        }
                        Err(err) => {
                            warn!("Failed to download sticker {sticker_id_owned}: {err}");
                        }
                    }
                });
            }
            MessageContent::Video {
                message_id,
                preview_local_path: None,
                ..
            } => {
                let msg_id = if message_id.is_empty() {
                    msg.id.clone()
                } else {
                    message_id.clone()
                };
                if msg_id.is_empty() {
                    return;
                }
                let key = format!("vprev:{msg_id}");
                if !self.media.try_claim(&key) {
                    return;
                }
                let ctx = self.clone();
                let db_msg_id = msg.id.clone();
                let epoch = self.cache_epoch.load(Ordering::Acquire);
                let mut session = self.session.subscribe();
                tokio::spawn(async move {
                    let _guard = ClaimGuard::new(ctx.media.clone(), key.clone());
                    let path_res =
                        if let Some(existing) = ctx.media.existing_video_preview_path(&msg_id) {
                            Ok(existing)
                        } else {
                            let Ok(_permit) = ctx.media_download_sem.acquire().await else {
                                return;
                            };
                            if session.has_changed().unwrap_or(true)
                                || ctx.cache_epoch.load(Ordering::Acquire) != epoch
                            {
                                return;
                            }
                            let hydrate_res = tokio::select! {
                                biased;
                                _ = session.changed() => return,
                                res = ctx.hydrate_raw_media_meta(&msg_id) => res,
                            };
                            if let Err(err) = hydrate_res {
                                Err(err)
                            } else {
                                let dl_res = tokio::select! {
                                    biased;
                                    _ = session.changed() => return,
                                    res = ctx.backend.download_media(&msg_id, true) => res,
                                };
                                match dl_res {
                                    Ok(bytes) => {
                                        if session.has_changed().unwrap_or(true)
                                            || ctx.cache_epoch.load(Ordering::Acquire) != epoch
                                        {
                                            return;
                                        }
                                        ctx.media.save_video_preview(&msg_id, &bytes).await
                                    }
                                    Err(err) => Err(err),
                                }
                            }
                        };

                    if session.has_changed().unwrap_or(true)
                        || ctx.cache_epoch.load(Ordering::Acquire) != epoch
                    {
                        return;
                    }
                    match path_res {
                        Ok(local_path) => {
                            let id_clone = db_msg_id.clone();
                            let path_clone = local_path.clone();
                            if let Err(err) = ctx
                                .with_store(move |s| {
                                    s.update_video_preview_path(&id_clone, &path_clone)
                                })
                                .await
                            {
                                warn!(
                                    "Failed to persist video preview path for {db_msg_id}: {err}"
                                );
                            }
                            if session.has_changed().unwrap_or(true)
                                || ctx.cache_epoch.load(Ordering::Acquire) != epoch
                            {
                                return;
                            }
                            ctx.emit(BackendEvent::MediaReady { key, local_path });
                        }
                        Err(err) => {
                            warn!("Failed to download video preview {msg_id}: {err}");
                        }
                    }
                });
            }
            _ => {}
        }
    }
}

struct ClaimGuard {
    media: MediaCacheManager,
    key: String,
}

impl ClaimGuard {
    fn new(media: MediaCacheManager, key: String) -> Self {
        Self { media, key }
    }
}

impl Drop for ClaimGuard {
    fn drop(&mut self) {
        self.media.release(&self.key);
    }
}

struct ResetFlagGuard(Arc<AtomicBool>);

impl Drop for ResetFlagGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

struct AuthGenGuard {
    authenticating: Arc<AtomicBool>,
    login_gen: Arc<AtomicU64>,
    gen: u64,
    active: bool,
}

impl AuthGenGuard {
    fn new(authenticating: Arc<AtomicBool>, login_gen: Arc<AtomicU64>, gen: u64) -> Self {
        Self {
            authenticating,
            login_gen,
            gen,
            active: true,
        }
    }

    fn disarm(&mut self) {
        self.active = false;
    }
}

impl Drop for AuthGenGuard {
    fn drop(&mut self) {
        if self.active && self.login_gen.load(Ordering::Acquire) == self.gen {
            self.authenticating.store(false, Ordering::Release);
        }
    }
}

/// Spawn the async backend worker loop on `rt` and return a [`BridgeHandle`] for the UI thread.
pub fn spawn_backend(
    rt: &tokio::runtime::Handle,
    backend: Arc<dyn LineBackend>,
    paths: AppPaths,
    repaint: Arc<dyn Fn() + Send + Sync>,
) -> Result<BridgeHandle> {
    paths.ensure_dirs()?;
    let db_path = paths.db_path.clone();
    let store = SqliteStore::open_in_memory()?;
    let cache_dir = paths.cache_dir.clone();
    let media = MediaCacheManager::new(paths.clone())?;
    let sound_player = Arc::new(NotificationSoundPlayer::new(cache_dir));
    let sound_config = Arc::new(StdMutex::new(NotificationSoundConfig::default()));
    let desktop_notifier = Arc::new(DesktopNotifier::new());
    let desktop_notify_config = Arc::new(StdMutex::new(DesktopNotificationConfig::default()));
    let window_focused = Arc::new(AtomicBool::new(true));

    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<UiCommand>();
    let (evt_tx, evt_rx) = std::sync::mpsc::channel::<BackendEvent>();
    let (incoming_tx, mut incoming_rx) = mpsc::unbounded_channel::<ProtocolEvent>();

    let (authenticated, mut auth_rx) = mpsc::unbounded_channel();
    let concealed = Arc::new(AtomicBool::new(false));
    let mut ctx = WorkerCtx {
        authenticating: Arc::new(AtomicBool::new(false)),
        authenticated,
        login_gen: Arc::new(AtomicU64::new(0)),
        qr_login_task: Arc::new(StdMutex::new(None)),
        retired: Arc::new(AtomicBool::new(false)),
        concealed: concealed.clone(),
        automation: Default::default(),
        downloads: Default::default(),
        cache_epoch: Arc::new(AtomicU64::new(0)),
        db_path,
        session: tokio::sync::watch::channel(()).0,
        backend,
        store: Arc::new(StdMutex::new(store)),
        media,
        sound_player,
        sound_config,
        desktop_notifier: desktop_notifier.clone(),
        desktop_notify_config,
        window_focused,
        my_mid: Arc::new(StdMutex::new(None)),
        active_chat_mid: Arc::new(StdMutex::new(None)),
        chat_mutation_seq: Arc::new(AtomicU64::new(0)),
        local_chat_mutations: Arc::new(StdMutex::new(HashMap::new())),
        avatar_download_sem: Arc::new(Semaphore::new(6)),
        media_download_sem: Arc::new(Semaphore::new(4)),
        refresh_in_flight: Arc::new(AtomicBool::new(false)),
        evt_tx,
        repaint,
        incoming_tx,
    };

    init_desktop_notification_listener(rt);
    let notification_click_ctx = ctx.clone();
    #[cfg(target_os = "linux")]
    {
        let listen_notifier = desktop_notifier.clone();
        let listen_ctx = notification_click_ctx.clone();
        rt.spawn(async move {
            let _ = listen_notifier
                .listen(move |chat_mid| {
                    listen_ctx.emit(BackendEvent::NotificationClicked { chat_mid });
                })
                .await;
        });
    }
    rt.spawn(async move {
        let mut ticker = tokio::time::interval(std::time::Duration::from_millis(150));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            ticker.tick().await;
            for chat_mid in drain_clicked_notification_chats() {
                notification_click_ctx.emit(BackendEvent::NotificationClicked { chat_mid });
            }
        }
    });

    rt.spawn(async move {
        let mut active_chat_mid: Option<String> = None;
        let mut timer = tokio::time::interval(std::time::Duration::from_secs(1));
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            tokio::select! {
                _ = timer.tick() => ctx.run_automation().await,
                Some((gen, profile)) = auth_rx.recv() => {
                    if gen != ctx.login_gen.load(Ordering::Acquire) {
                        continue;
                    }
                    ctx.authenticating.store(false, Ordering::Release);
                    ctx.abort_auth_task();
                    if ctx.my_mid().is_some() { continue; }
                    (ctx.incoming_tx, incoming_rx) = mpsc::unbounded_channel();
                    if let Err(err) = ctx.activate(paths.clone(), profile).await {
                        ctx.emit(BackendEvent::AuthStateChanged(AuthState::Error(err.to_string())));
                    }
                }
                maybe_cmd = cmd_rx.recv() => {
                    let Some(cmd) = maybe_cmd else { break; };
                    if !ctx.allow_command(&cmd) { continue; }
                    if matches!(cmd, UiCommand::Logout) {
                        // Retire outstanding tasks before clearing the departing account.
                        ctx.retired.store(true, Ordering::Release);
                        ctx.retired = Arc::new(AtomicBool::new(false));
                        (ctx.incoming_tx, incoming_rx) = mpsc::unbounded_channel();
                    }
                    handle_command(&ctx, &mut active_chat_mid, cmd).await;
                }
                maybe_ev = incoming_rx.recv() => {
                    let Some(ev) = maybe_ev else {
                        continue;
                    };
                    handle_protocol_event(&ctx, active_chat_mid.as_deref(), ev).await;
                }
            }
        }
    });

    Ok(BridgeHandle {
        concealed,
        cmd_tx,
        evt_rx,
        desktop_notifier,
    })
}

async fn send_outgoing_image_message(
    worker: &WorkerCtx,
    chat_mid: &str,
    file_path: &std::path::Path,
) -> Result<()> {
    let mut msg = worker.backend.send_image(chat_mid, file_path).await?;
    let mut cached_path_opt = None;
    match worker.media.copy_outgoing_image(&msg.id, file_path).await {
        Ok(cached_path) => {
            msg.content = MessageContent::Image {
                message_id: msg.id.clone(),
                local_path: Some(cached_path.clone()),
            };
            cached_path_opt = Some(cached_path);
        }
        Err(err) => {
            warn!("Failed to copy outgoing image to cache: {err}");
        }
    }
    let to_save = msg.clone();
    if let Err(err) = worker.with_store(move |s| s.upsert_message(&to_save)).await {
        warn!("Failed to store outgoing image message: {err}");
    }
    if let Some(cached_path) = cached_path_opt {
        worker.emit(BackendEvent::MediaReady {
            key: format!("img:{}", msg.id),
            local_path: cached_path,
        });
    }
    worker.emit(BackendEvent::MessageReceived(msg));
    Ok(())
}

async fn send_outgoing_file_message(
    worker: &WorkerCtx,
    chat_mid: &str,
    file_path: &std::path::Path,
) -> Result<()> {
    let mut msg = worker.backend.send_file(chat_mid, file_path).await?;
    let (file_name, file_size) = match &msg.content {
        MessageContent::File {
            file_name,
            file_size,
            ..
        } => (file_name.clone(), *file_size),
        _ => (
            file_path
                .file_name()
                .and_then(|n| n.to_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("file")
                .to_string(),
            0,
        ),
    };

    let mut cached_path_opt = None;
    match tokio::fs::read(file_path).await {
        Ok(bytes) if !bytes.is_empty() => {
            match worker
                .media
                .save_media_file(&msg.id, MediaKind::File, Some(&file_name), &bytes)
                .await
            {
                Ok(cached_path) => {
                    msg.content = MessageContent::File {
                        message_id: msg.id.clone(),
                        file_name: file_name.clone(),
                        file_size: if file_size > 0 {
                            file_size
                        } else {
                            bytes.len() as u64
                        },
                        local_path: Some(cached_path.clone()),
                    };
                    cached_path_opt = Some(cached_path);
                }
                Err(err) => {
                    warn!(
                        "Failed to cache outgoing file {}: {err}",
                        file_path.display()
                    );
                }
            }
        }
        Ok(_) => {}
        Err(err) => {
            warn!(
                "Failed to read outgoing file {} for caching: {err}",
                file_path.display()
            );
        }
    }

    let to_save = msg.clone();
    if let Err(err) = worker.with_store(move |s| s.upsert_message(&to_save)).await {
        warn!("Failed to store outgoing file message: {err}");
    }
    if let Some(cached_path) = cached_path_opt {
        worker.emit(BackendEvent::MediaReady {
            key: format!("media:{}", msg.id),
            local_path: cached_path,
        });
    }
    worker.emit(BackendEvent::MessageReceived(msg));
    Ok(())
}

async fn handle_command(ctx: &WorkerCtx, active_chat_mid: &mut Option<String>, cmd: UiCommand) {
    match cmd {
        UiCommand::Automation(change) => ctx.change_automation(change).await,
        UiCommand::RestoreSession => {
            ctx.abort_auth_task();
            let gen = ctx.login_gen.fetch_add(1, Ordering::AcqRel) + 1;
            ctx.emit(BackendEvent::AuthStateChanged(AuthState::Initializing));
            let worker = ctx.clone();
            let handle = tokio::spawn(async move {
                let mut auth_guard = AuthGenGuard::new(
                    Arc::clone(&worker.authenticating),
                    Arc::clone(&worker.login_gen),
                    gen,
                );
                let res = tokio::time::timeout(
                    Duration::from_secs(20),
                    worker.backend.restore_session(),
                )
                .await;
                if worker.login_gen.load(Ordering::Acquire) != gen {
                    return;
                }
                match res {
                    Ok(Ok(Some(profile))) => {
                        if worker.authenticated.send((gen, profile)).is_ok() {
                            auth_guard.disarm();
                        }
                    }
                    Ok(Ok(None)) => {
                        worker.emit(BackendEvent::AuthStateChanged(AuthState::LoggedOut));
                    }
                    Ok(Err(err)) => {
                        worker.emit(BackendEvent::AuthStateChanged(AuthState::LoggedOut));
                        worker.emit(BackendEvent::ErrorToast(format!(
                            "Session restoration failed: {err}"
                        )));
                    }
                    Err(_) => {
                        worker.emit(BackendEvent::AuthStateChanged(AuthState::LoggedOut));
                        worker.emit(BackendEvent::ErrorToast(
                            "ตรวจสอบเซสชันเดิมหมดเวลา โปรดลองเข้าสู่ระบบด้วย QR".to_string(),
                        ));
                    }
                }
            });
            ctx.set_auth_task(handle.abort_handle());
        }

        UiCommand::StartQrLogin => {
            ctx.abort_auth_task();
            let gen = ctx.login_gen.fetch_add(1, Ordering::AcqRel) + 1;
            ctx.emit(BackendEvent::AuthStateChanged(AuthState::WaitingForQrScan));
            let worker = ctx.clone();
            let handle = tokio::spawn(async move {
                let mut auth_guard = AuthGenGuard::new(
                    Arc::clone(&worker.authenticating),
                    Arc::clone(&worker.login_gen),
                    gen,
                );
                let last_qr_url = Arc::new(StdMutex::new(String::new()));

                let qr_ctx = worker.clone();
                let qr_url_store = Arc::clone(&last_qr_url);
                let on_qr = Arc::new(move |url: String| {
                    if qr_ctx.login_gen.load(Ordering::Acquire) != gen {
                        return;
                    }
                    if let Ok(mut guard) = qr_url_store.lock() {
                        *guard = url.clone();
                    }
                    qr_ctx.emit(BackendEvent::QrChallengeUpdated { url, pin: None });
                });

                let pin_ctx = worker.clone();
                let pin_url_store = Arc::clone(&last_qr_url);
                let on_pin = Arc::new(move |pin: String| {
                    if pin_ctx.login_gen.load(Ordering::Acquire) != gen {
                        return;
                    }
                    let current_url = pin_url_store
                        .lock()
                        .map(|g| g.clone())
                        .unwrap_or_default();
                    pin_ctx.emit(BackendEvent::AuthStateChanged(
                        AuthState::WaitingForPinVerification(pin.clone()),
                    ));
                    pin_ctx.emit(BackendEvent::QrChallengeUpdated {
                        url: current_url,
                        pin: Some(pin),
                    });
                });

                match worker.backend.login_with_qr(on_qr, on_pin).await {
                    Ok(profile) => {
                        if worker.login_gen.load(Ordering::Acquire) == gen
                            && worker.authenticated.send((gen, profile)).is_ok()
                        {
                            auth_guard.disarm();
                        }
                    }
                    Err(err) => {
                        if worker.login_gen.load(Ordering::Acquire) != gen {
                            return;
                        }
                        let msg = err.to_string();
                        worker.emit(BackendEvent::AuthStateChanged(AuthState::Error(msg.clone())));
                        worker.emit(BackendEvent::ErrorToast(format!("QR login failed: {msg}")));
                    }
                }
            });
            ctx.set_auth_task(handle.abort_handle());
        }

        UiCommand::RefreshChats => {
            ctx.emit_cached_chats().await;
            ctx.spawn_refresh_chats();
        }

        UiCommand::SelectChat { chat_mid } => {
            *active_chat_mid = Some(chat_mid.clone());
            ctx.set_active_chat_mid(Some(chat_mid.clone()));
            ctx.record_chat_mutation(&chat_mid);

            let mid_for_read = chat_mid.clone();
            if let Err(err) = ctx.with_store(move |s| s.mark_chat_read(&mid_for_read)).await {
                warn!("Failed to mark chat {chat_mid} read: {err}");
            }
            ctx.emit_cached_chats().await;

            // Emit cached read receipts immediately if present.
            let mid_for_receipts = chat_mid.clone();
            match ctx
                .with_store(move |s| s.list_read_receipts(&mid_for_receipts))
                .await
            {
                Ok(receipts) if !receipts.is_empty() => {
                    ctx.emit(BackendEvent::ReadReceiptsUpdated {
                        chat_mid: chat_mid.clone(),
                        receipts,
                    });
                }
                Ok(_) => {}
                Err(err) => {
                    warn!("Failed to read cached read receipts for {chat_mid}: {err}");
                }
            }

            // Emit cached messages immediately.
            let mid_for_cache = chat_mid.clone();
            let mut cached_newest_id: Option<String> = None;
            match ctx
                .with_store(move |s| s.list_messages_paged(&mid_for_cache, None, 50))
                .await
            {
                Ok(cached) => {
                    cached_newest_id = cached.last().map(|m| m.id.clone());
                    ctx.emit(BackendEvent::MessagesLoaded {
                        chat_mid: chat_mid.clone(),
                        messages: cached,
                        prepend: false,
                    });
                }
                Err(err) => {
                    warn!("Failed to read cached messages for {chat_mid}: {err}");
                }
            }

            // Fetch fresh messages from backend asynchronously so slow RPCs never block other UiCommands.
            let worker = ctx.clone();
            let mid_for_fetch = chat_mid.clone();
            let mut session = ctx.session.subscribe();
            tokio::spawn(async move {
                let mut newest_msg_id = cached_newest_id;
                let fetch_res = tokio::select! {
                    biased;
                    _ = session.changed() => return,
                    res = worker.backend.fetch_recent_messages(&mid_for_fetch, 50) => res,
                };
                if session.has_changed().unwrap_or(true) {
                    return;
                }
                match fetch_res {
                    Ok(fresh) => {
                        worker.persist_raw_media_metas(&fresh).await;
                        if session.has_changed().unwrap_or(true) {
                            return;
                        }
                        let cache = worker.clone();
                        let fresh = match tokio::task::spawn_blocking(move || {
                            let mut msgs = fresh;
                            for msg in &mut msgs {
                                cache.restore_sent_image_path(msg);
                            }
                            msgs
                        })
                        .await
                        {
                            Ok(msgs) => msgs,
                            Err(err) => {
                                warn!("Failed to restore sent media paths: {err}");
                                return;
                            }
                        };
                        if session.has_changed().unwrap_or(true) {
                            return;
                        }
                        if let Err(err) = worker
                            .with_store(move |s| s.upsert_messages(&fresh))
                            .await
                        {
                            worker.emit(BackendEvent::ErrorToast(format!(
                                "Failed to cache messages locally: {err}"
                            )));
                            return;
                        }
                        if session.has_changed().unwrap_or(true) {
                            return;
                        }

                        let mid_for_reload = mid_for_fetch.clone();
                        match worker
                            .with_store(move |s| s.list_messages_paged(&mid_for_reload, None, 50))
                            .await
                        {
                            Ok(updated) => {
                                if session.has_changed().unwrap_or(true) {
                                    return;
                                }
                                if let Some(last_id) = updated.last().map(|m| m.id.clone()) {
                                    newest_msg_id = Some(last_id);
                                }
                                worker.hydrate_cached_media_paths_from_disk(&updated);
                                worker.spawn_media_downloads_for_messages(
                                    select_tail_for_prefetch(&updated, LAZY_TAIL_PREFETCH_COUNT),
                                );
                                worker.emit(BackendEvent::MessagesLoaded {
                                    chat_mid: mid_for_fetch.clone(),
                                    messages: updated,
                                    prepend: false,
                                });
                                worker.emit_cached_chats().await;

                                if !session.has_changed().unwrap_or(true)
                                    && worker.window_focused.load(Ordering::Relaxed)
                                    && !worker.concealed.load(Ordering::Acquire)
                                    && worker.current_active_chat_mid().as_deref()
                                        == Some(mid_for_fetch.as_str())
                                {
                                    if let Some(last_id) = newest_msg_id {
                                        worker.spawn_mark_chat_read(mid_for_fetch, last_id);
                                    }
                                }
                            }
                            Err(err) => {
                                worker.emit(BackendEvent::ErrorToast(format!(
                                    "Failed to reload cached messages: {err}"
                                )));
                            }
                        }
                    }
                    Err(err) => {
                        worker.emit(BackendEvent::ErrorToast(format!(
                            "Failed to fetch recent messages: {err}"
                        )));
                    }
                }
            });

            ctx.spawn_fetch_read_range(chat_mid.clone());
            ctx.spawn_fetch_announcements(chat_mid);
        }

        UiCommand::ClearActiveChat => {
            *active_chat_mid = None;
            ctx.set_active_chat_mid(None);
        }

        UiCommand::SaveOpenTabs { json } => {
            if let Err(err) = ctx
                .with_store(move |s| s.set_meta(OPEN_TABS_META_KEY, &json))
                .await
            {
                warn!("Failed to persist open tabs: {err}");
            }
        }

        UiCommand::LoadOlderMessages {
            chat_mid,
            before_ts,
        } => {
            let mid_clone = chat_mid.clone();
            match ctx
                .with_store(move |s| s.list_messages_paged(&mid_clone, Some(before_ts), 40))
                .await
            {
                Ok(older) => {
                    ctx.hydrate_cached_media_paths_from_disk(&older);
                    ctx.emit(BackendEvent::MessagesLoaded {
                        chat_mid,
                        messages: older,
                        prepend: true,
                    });
                }
                Err(err) => {
                    ctx.emit(BackendEvent::ErrorToast(format!(
                        "Failed to load older messages: {err}"
                    )));
                }
            }
        }

        UiCommand::SaveChatTools(tools) => {
            let Some(account) = ctx.my_mid() else { return };
            if let Err(err) = ctx
                .with_store(move |s| s.save_chat_tools(&account, &tools))
                .await
            {
                ctx.emit(BackendEvent::ErrorToast(format!(
                    "บันทึกการตั้งค่าแชตไม่ได้ {err}"
                )));
            }
        }
        UiCommand::SetSavedMessage { message_id, saved } => {
            let Some(account) = ctx.my_mid() else { return };
            match ctx
                .with_store(move |s| {
                    s.set_saved_message(&account, &message_id, saved)?;
                    s.saved_messages(&account)
                })
                .await
            {
                Ok(hits) => {
                    ctx.emit(BackendEvent::SavedMessagesLoaded(hits));
                    ctx.emit(BackendEvent::InfoToast(
                        if saved {
                            "บันทึกข้อความแล้ว"
                        } else {
                            "นำออกจากรายการแล้ว"
                        }
                        .into(),
                    ));
                }
                Err(err) => ctx.emit(BackendEvent::ErrorToast(format!(
                    "แก้ไขรายการบันทึกไม่ได้ {err}"
                ))),
            }
        }
        UiCommand::Flush(done) => {
            let _ = done.send(());
        }
        UiCommand::SaveDraft { chat_mid, text } => {
            let Some(account) = ctx.my_mid() else { return };
            if let Err(err) = ctx
                .with_store(move |s| s.save_draft(&account, &chat_mid, &text))
                .await
            {
                ctx.emit(BackendEvent::ErrorToast(format!("บันทึกข้อความร่างไม่ได้ {err}")));
            }
        }
        UiCommand::JumpToMessage {
            chat_mid,
            message_id,
        } => {
            let mid = chat_mid.clone();
            let id = message_id.clone();
            match ctx.with_store(move |s| s.message_context(&mid, &id)).await {
                Ok(messages) if !messages.is_empty() => {
                    ctx.hydrate_cached_media_paths_from_disk(&messages);
                    ctx.emit(BackendEvent::MessageContext {
                        chat_mid,
                        message_id,
                        messages,
                    });
                }
                Ok(_) => ctx.emit(BackendEvent::ErrorToast("ไม่พบข้อความนี้ในเครื่องแล้ว".into())),
                Err(err) => ctx.emit(BackendEvent::ErrorToast(format!("เปิดข้อความไม่ได้ {err}"))),
            }
        }
        UiCommand::SendText {
            chat_mid,
            text,
            reply_to_message_id,
            mentions,
        } => {
            if !mentions.is_empty() {
                let worker = ctx.clone();
                tokio::spawn(async move {
                    match worker
                        .backend
                        .send_text_with_mentions(
                            &chat_mid,
                            &text,
                            reply_to_message_id.as_deref(),
                            &mentions,
                        )
                        .await
                    {
                        Ok(msg) => {
                            let to_save = msg.clone();
                            if let Err(err) =
                                worker.with_store(move |s| s.upsert_message(&to_save)).await
                            {
                                warn!("Failed to store outgoing text message: {err}");
                            }
                            worker.emit(BackendEvent::MessageReceived(msg));
                            worker.emit_cached_chats().await;
                        }
                        Err(err) => {
                            worker.emit(BackendEvent::ErrorToast(format!(
                                "Failed to send text: {err}"
                            )));
                        }
                    }
                });
                return;
            }
            let Some(account) = ctx.my_mid() else {
                ctx.emit(BackendEvent::DraftSaveFailed { chat_mid, text });
                return;
            };
            if !ctx.automation.online() {
                ctx.queue_offline(account, chat_mid, text, reply_to_message_id)
                    .await;
                return;
            }
            let owner = account.clone();
            let mid = chat_mid.clone();
            let body = text.clone();
            match ctx
                .with_store(move |s| {
                    s.enqueue_text(&owner, &mid, &body, reply_to_message_id.as_deref())
                })
                .await
            {
                Ok(item) => ctx.send_pending(account, item),
                Err(err) => {
                    ctx.emit(BackendEvent::DraftSaveFailed { chat_mid, text });
                    ctx.emit(BackendEvent::ErrorToast(format!(
                        "ไม่ได้ส่งข้อความ เพราะบันทึกไม่ได้ {err}"
                    )));
                }
            }
        }
        UiCommand::RetryText(id) => {
            if !ctx.automation.online() {
                ctx.emit(BackendEvent::ErrorToast("โปรดเชื่อมต่อก่อนส่งซ้ำ".into()));
                return;
            }
            let Some(account) = ctx.my_mid() else { return };
            let owner = account.clone();
            match ctx.with_store(move |s| s.claim_retry(&owner, id)).await {
                Ok(Some(item)) => ctx.send_pending(account, item),
                Ok(None) => {}
                Err(err) => ctx.emit(BackendEvent::ErrorToast(format!("ส่งซ้ำไม่ได้ {err}"))),
            }
        }
        UiCommand::DiscardText(id) => {
            let Some(account) = ctx.my_mid() else { return };
            match ctx
                .with_store(move |s| s.remove_text(&account, id, false))
                .await
            {
                Ok(true) => ctx.emit(BackendEvent::OutboxRemoved(id)),
                Ok(false) => {}
                Err(err) => ctx.emit(BackendEvent::ErrorToast(format!("ลบข้อความไม่ได้ {err}"))),
            }
        }

        UiCommand::ReactMessage {
            chat_mid,
            message_id,
            reaction,
        } => {
            let worker = ctx.clone();
            let mut session = ctx.session.subscribe();
            tokio::spawn(async move {
                let res = tokio::select! {
                    biased;
                    _ = session.changed() => return,
                    r = worker.backend.react_message(&chat_mid, &message_id, reaction) => r,
                };
                if session.has_changed().unwrap_or(true) {
                    return;
                }
                match res {
                    Ok(()) => {
                        let reactor_mid = worker.my_mid().unwrap_or_else(|| "me".to_string());
                        let msg_id_for_db = message_id.clone();
                        let updated_at = now_ms();
                        match worker
                            .with_store(move |s| {
                                match reaction {
                                    Some(kind) => s.upsert_message_reaction(
                                        &msg_id_for_db,
                                        &reactor_mid,
                                        kind,
                                        updated_at,
                                    )?,
                                    None => {
                                        s.remove_message_reaction(&msg_id_for_db, &reactor_mid)?
                                    }
                                }
                                s.list_message_reactions(&msg_id_for_db)
                            })
                            .await
                        {
                            Ok(reactions) => {
                                if session.has_changed().unwrap_or(true) {
                                    return;
                                }
                                worker.emit(BackendEvent::MessageReactionsUpdated {
                                    chat_mid,
                                    message_id,
                                    reactions,
                                });
                            }
                            Err(err) => {
                                warn!("Failed to persist reaction for {message_id}: {err}");
                            }
                        }
                    }
                    Err(err) => {
                        worker.emit(BackendEvent::ErrorToast(format!(
                            "ส่งรีแอคชันไม่สำเร็จ: {err}"
                        )));
                    }
                }
            });
        }

        UiCommand::UnsendMessage {
            chat_mid,
            message_id,
        } => {
            let worker = ctx.clone();
            let mut session = ctx.session.subscribe();
            tokio::spawn(async move {
                let res = tokio::select! {
                    biased;
                    _ = session.changed() => return,
                    r = worker.backend.unsend_message(&chat_mid, &message_id) => r,
                };
                if session.has_changed().unwrap_or(true) {
                    return;
                }
                match res {
                    Ok(()) => {
                        // Serialize reminder cleanup with other automation changes.
                        let _ = worker.incoming_tx.send(ProtocolEvent::MessageUnsent {
                            chat_mid,
                            message_id,
                        });
                    }
                    Err(err) => {
                        worker.emit(BackendEvent::ErrorToast(format!(
                            "ยกเลิกข้อความไม่สำเร็จ: {err}"
                        )));
                    }
                }
            });
        }

        UiCommand::SendImage {
            chat_mid,
            file_path,
        } => {
            ctx.emit(BackendEvent::InfoToast("กำลังส่งรูปภาพ...".to_string()));
            let worker = ctx.clone();
            let epoch = ctx.cache_epoch.load(Ordering::Acquire);
            let mut session = ctx.session.subscribe();
            tokio::spawn(async move {
                let res = tokio::select! {
                    biased;
                    _ = session.changed() => return,
                    r = worker.backend.send_image(&chat_mid, &file_path) => r,
                };
                if session.has_changed().unwrap_or(true) {
                    return;
                }
                match res {
                    Ok(mut msg) => {
                        let mut cached_path_opt = None;
                        if worker.cache_epoch.load(Ordering::Acquire) == epoch {
                            match worker.media.copy_outgoing_image(&msg.id, &file_path).await {
                                Ok(cached_path)
                                    if worker.cache_epoch.load(Ordering::Acquire) == epoch =>
                                {
                                    msg.content = MessageContent::Image {
                                        message_id: msg.id.clone(),
                                        local_path: Some(cached_path.clone()),
                                    };
                                    cached_path_opt = Some(cached_path);
                                }
                                Ok(_) => {
                                    msg.content = MessageContent::Image {
                                        message_id: msg.id.clone(),
                                        local_path: None,
                                    };
                                }
                                Err(err) => {
                                    warn!("Failed to copy outgoing image to cache: {err}");
                                }
                            }
                        } else {
                            msg.content = MessageContent::Image {
                                message_id: msg.id.clone(),
                                local_path: None,
                            };
                        }
                        if session.has_changed().unwrap_or(true) {
                            return;
                        }
                        let to_save = msg.clone();
                        if let Err(err) = worker.with_store(move |s| s.upsert_message(&to_save)).await
                        {
                            warn!("Failed to store outgoing image message: {err}");
                        }
                        if session.has_changed().unwrap_or(true) {
                            return;
                        }
                        worker.persist_raw_media_metas(std::slice::from_ref(&msg)).await;
                        if session.has_changed().unwrap_or(true) {
                            return;
                        }
                        if let Some(cached_path) = cached_path_opt {
                            if worker.cache_epoch.load(Ordering::Acquire) == epoch {
                                worker.emit(BackendEvent::MediaReady {
                                    key: format!("img:{}", msg.id),
                                    local_path: cached_path,
                                });
                            }
                        }
                        worker.emit(BackendEvent::MessageReceived(msg));
                        worker.emit_cached_chats().await;
                        worker.emit(BackendEvent::InfoToast("ส่งรูปภาพแล้ว".to_string()));
                    }
                    Err(err) => {
                        worker.emit(BackendEvent::ErrorToast(format!(
                            "Failed to send image: {err}"
                        )));
                    }
                }
            });
        }

        UiCommand::SendFile {
            chat_mid,
            file_path,
        } => {
            ctx.emit(BackendEvent::InfoToast("กำลังส่งไฟล์...".to_string()));
            let worker = ctx.clone();
            let epoch = ctx.cache_epoch.load(Ordering::Acquire);
            let mut session = ctx.session.subscribe();
            tokio::spawn(async move {
                let res = tokio::select! {
                    biased;
                    _ = session.changed() => return,
                    r = worker.backend.send_file(&chat_mid, &file_path) => r,
                };
                if session.has_changed().unwrap_or(true) {
                    return;
                }
                match res {
                    Ok(mut msg) => {
                        let (file_name, file_size) = match &msg.content {
                            MessageContent::File {
                                file_name,
                                file_size,
                                ..
                            } => (file_name.clone(), *file_size),
                            _ => (
                                file_path
                                    .file_name()
                                    .map(|n| n.to_string_lossy().into_owned())
                                    .filter(|s| !s.trim().is_empty())
                                    .unwrap_or_else(|| "file".to_string()),
                                0,
                            ),
                        };

                        let mut cached_path_opt = None;
                        let src_len = tokio::fs::metadata(&file_path)
                            .await
                            .ok()
                            .filter(|m| m.is_file())
                            .map(|m| m.len())
                            .unwrap_or(0);
                        let effective_size = if file_size > 0 { file_size } else { src_len };
                        if src_len > 0 && worker.cache_epoch.load(Ordering::Acquire) == epoch {
                            let dest = worker.media.media_file_path(
                                &msg.id,
                                MediaKind::File,
                                Some(&file_name),
                            );
                            let src_copy = file_path.clone();
                            let dest_copy = dest.clone();
                            match tokio::task::spawn_blocking(move || {
                                crate::media::copy_file_atomic(&src_copy, &dest_copy)
                            })
                            .await
                            {
                                Ok(Ok(()))
                                    if worker.cache_epoch.load(Ordering::Acquire) == epoch =>
                                {
                                    msg.content = MessageContent::File {
                                        message_id: msg.id.clone(),
                                        file_name: file_name.clone(),
                                        file_size: effective_size,
                                        local_path: Some(dest.clone()),
                                    };
                                    cached_path_opt = Some(dest);
                                }
                                Ok(Ok(())) => {
                                    msg.content = MessageContent::File {
                                        message_id: msg.id.clone(),
                                        file_name: file_name.clone(),
                                        file_size: effective_size,
                                        local_path: None,
                                    };
                                }
                                Ok(Err(err)) => {
                                    warn!(
                                        "Failed to cache outgoing file {}: {err}",
                                        file_path.display()
                                    );
                                }
                                Err(err) => {
                                    warn!(
                                        "Failed to join outgoing file copy worker {}: {err}",
                                        file_path.display()
                                    );
                                }
                            }
                        } else if worker.cache_epoch.load(Ordering::Acquire) != epoch {
                            msg.content = MessageContent::File {
                                message_id: msg.id.clone(),
                                file_name: file_name.clone(),
                                file_size: effective_size,
                                local_path: None,
                            };
                        }
                        if session.has_changed().unwrap_or(true) {
                            return;
                        }

                        let to_save = msg.clone();
                        if let Err(err) = worker.with_store(move |s| s.upsert_message(&to_save)).await
                        {
                            warn!("Failed to store outgoing file message: {err}");
                        }
                        if session.has_changed().unwrap_or(true) {
                            return;
                        }
                        worker.persist_raw_media_metas(std::slice::from_ref(&msg)).await;
                        if session.has_changed().unwrap_or(true) {
                            return;
                        }
                        if let Some(cached_path) = cached_path_opt {
                            if worker.cache_epoch.load(Ordering::Acquire) == epoch {
                                worker.emit(BackendEvent::MediaReady {
                                    key: format!("media:{}", msg.id),
                                    local_path: cached_path,
                                });
                            }
                        }
                        worker.emit(BackendEvent::MessageReceived(msg));
                        worker.emit_cached_chats().await;
                        worker.emit(BackendEvent::InfoToast("ส่งไฟล์แล้ว".to_string()));
                    }
                    Err(err) => {
                        worker.emit(BackendEvent::ErrorToast(format!(
                            "Failed to send file: {err}"
                        )));
                    }
                }
            });
        }

        UiCommand::SendAttachments { chat_mid, items } => {
            if items.is_empty() {
                return;
            }
            let total = items.len();
            let start_toast = if total == 1 {
                "กำลังส่งไฟล์แนบ...".to_string()
            } else {
                format!("กำลังส่ง {total} ไฟล์...")
            };
            ctx.emit(BackendEvent::InfoToast(start_toast));
            let worker = ctx.clone();
            tokio::spawn(async move {
                let mut failed = 0usize;
                for item in items {
                    let result = match &item {
                        OutgoingAttachment::Image(path) => {
                            send_outgoing_image_message(&worker, &chat_mid, path).await
                        }
                        OutgoingAttachment::File(path) => {
                            send_outgoing_file_message(&worker, &chat_mid, path).await
                        }
                    };
                    if let Err(err) = result {
                        failed += 1;
                        let path = match &item {
                            OutgoingAttachment::Image(p) | OutgoingAttachment::File(p) => p,
                        };
                        let name = path
                            .file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or("file");
                        worker.emit(BackendEvent::ErrorToast(format!(
                            "ส่งไฟล์แนบ {name} ไม่สำเร็จ: {err}"
                        )));
                    }
                }
                worker.emit_cached_chats().await;
                if failed == 0 {
                    let done = if total == 1 {
                        "ส่งไฟล์แนบแล้ว".to_string()
                    } else {
                        format!("ส่งไฟล์แนบแล้ว {total} ไฟล์")
                    };
                    worker.emit(BackendEvent::InfoToast(done));
                }
            });
        }

        UiCommand::CaptureScreenshot { chat_mid } => {
            let worker = ctx.clone();
            tokio::spawn(async move {
                let dest_dir = worker.media.images_dir().to_path_buf();
                match crate::media::screenshot::capture_interactive_screenshot(&dest_dir).await {
                    Ok(crate::media::screenshot::ScreenshotOutcome::Captured(file_path)) => {
                        worker.emit(BackendEvent::ScreenshotCaptured {
                            chat_mid,
                            file_path,
                        });
                    }
                    Ok(crate::media::screenshot::ScreenshotOutcome::Cancelled) => {}
                    Err(err) => {
                        worker.emit(BackendEvent::ErrorToast(format!(
                            "แคปหน้าจอไม่สำเร็จ: {err}"
                        )));
                    }
                }
            });
        }

        UiCommand::SendSticker {
            chat_mid,
            package_id,
            sticker_id,
            version,
            stkopt,
        } => {
            let worker = ctx.clone();
            let epoch = ctx.cache_epoch.load(Ordering::Acquire);
            let mut session = ctx.session.subscribe();
            tokio::spawn(async move {
                let res = tokio::select! {
                    biased;
                    _ = session.changed() => return,
                    r = worker.backend.send_sticker(
                        &chat_mid,
                        &package_id,
                        &sticker_id,
                        &version,
                        stkopt.as_deref(),
                    ) => r,
                };
                if session.has_changed().unwrap_or(true) {
                    return;
                }
                match res {
                    Ok(mut msg) => {
                        if worker.cache_epoch.load(Ordering::Acquire) == epoch {
                            let cached_sticker = worker.media.sticker_cache_path(&sticker_id);
                            let check_path = cached_sticker.clone();
                            let exists = tokio::task::spawn_blocking(move || {
                                crate::media::is_non_empty_file(&check_path)
                            })
                            .await
                            .unwrap_or(false);
                            if exists && worker.cache_epoch.load(Ordering::Acquire) == epoch {
                                msg.content = MessageContent::Sticker {
                                    package_id: package_id.clone(),
                                    sticker_id: sticker_id.clone(),
                                    local_path: Some(cached_sticker),
                                };
                            }
                        }
                        let to_save = msg.clone();
                        if let Err(err) = worker.with_store(move |s| s.upsert_message(&to_save)).await
                        {
                            warn!("Failed to store outgoing sticker message: {err}");
                        }
                        if session.has_changed().unwrap_or(true) {
                            return;
                        }
                        worker.spawn_media_download_for_message(&msg);
                        worker.emit(BackendEvent::MessageReceived(msg));
                        worker.emit_cached_chats().await;
                    }
                    Err(err) => {
                        warn!(
                            "Failed to send sticker (pkg={package_id}, id={sticker_id}, ver={version}) to {chat_mid}: {err:#}"
                        );
                        let detail = format!("{err:#}");
                        let toast = if detail.contains("USER_NOT_STICKER_OWNER") {
                            "ไม่สามารถส่งสติกเกอร์ชุดนี้ได้ (บัญชีไม่ได้เป็นเจ้าของชุดสติกเกอร์นี้)"
                                .to_string()
                        } else {
                            format!("ส่งสติกเกอร์ไม่สำเร็จ: {detail}")
                        };
                        worker.emit(BackendEvent::ErrorToast(toast));
                    }
                }
            });
        }

        UiCommand::RefreshStickerPacks => {
            ctx.spawn_refresh_sticker_packs();
        }

        UiCommand::PrefetchSticker { sticker_id } => {
            if sticker_id.is_empty() {
                return;
            }
            let key = format!("sticker:{sticker_id}");
            let cached = ctx.media.sticker_cache_path(&sticker_id);
            let epoch = ctx.cache_epoch.load(Ordering::Acquire);
            if crate::media::is_non_empty_file(&cached) {
                if ctx.cache_epoch.load(Ordering::Acquire) == epoch {
                    ctx.emit(BackendEvent::MediaReady {
                        key,
                        local_path: cached,
                    });
                }
                return;
            }

            if !ctx.media.try_claim(&key) {
                return;
            }
            let worker = ctx.clone();
            let mut session = ctx.session.subscribe();
            tokio::spawn(async move {
                let _guard = ClaimGuard::new(worker.media.clone(), key.clone());
                let Ok(_permit) = worker.media_download_sem.acquire().await else {
                    return;
                };
                if session.has_changed().unwrap_or(true)
                    || worker.cache_epoch.load(Ordering::Acquire) != epoch
                {
                    return;
                }
                let res = tokio::select! {
                    biased;
                    _ = session.changed() => return,
                    r = worker.media.ensure_sticker(&sticker_id) => r,
                };
                if session.has_changed().unwrap_or(true)
                    || worker.cache_epoch.load(Ordering::Acquire) != epoch
                {
                    return;
                }
                match res {
                    Ok(local_path) => {
                        worker.emit(BackendEvent::MediaReady { key, local_path });
                    }
                    Err(err) => {
                        warn!("Failed to prefetch sticker {sticker_id}: {err}");
                    }
                }
            });
        }

        UiCommand::PrefetchMedia { message_id, kind } => {
            if message_id.trim().is_empty() {
                return;
            }
            let (key, existing) = match kind {
                MediaKind::Image => (
                    format!("img:{message_id}"),
                    ctx.media.existing_image_path(&message_id),
                ),
                MediaKind::VideoPreview => (
                    format!("vprev:{message_id}"),
                    ctx.media.existing_video_preview_path(&message_id),
                ),
                _ => return,
            };

            if let Some(local_path) = existing {
                let worker = ctx.clone();
                let id_for_db = message_id.clone();
                let path_for_db = local_path.clone();
                let epoch = ctx.cache_epoch.load(Ordering::Acquire);
                tokio::spawn(async move {
                    if worker.cache_epoch.load(Ordering::Acquire) != epoch {
                        return;
                    }
                    let res = match kind {
                        MediaKind::Image => {
                            worker
                                .with_store(move |s| {
                                    s.update_media_local_path(&id_for_db, &path_for_db)
                                })
                                .await
                        }
                        MediaKind::VideoPreview => {
                            worker
                                .with_store(move |s| {
                                    s.update_video_preview_path(&id_for_db, &path_for_db)
                                })
                                .await
                        }
                        _ => Ok(()),
                    };
                    if let Err(err) = res {
                        warn!("Failed to persist prefetched cached media path for {message_id}: {err}");
                    }
                    if worker.cache_epoch.load(Ordering::Acquire) != epoch {
                        return;
                    }
                    worker.emit(BackendEvent::MediaReady { key, local_path });
                });
                return;
            }

            if !ctx.media.try_claim(&key) {
                return;
            }
            let worker = ctx.clone();
            let epoch = ctx.cache_epoch.load(Ordering::Acquire);
            let mut session = ctx.session.subscribe();
            tokio::spawn(async move {
                let _guard = ClaimGuard::new(worker.media.clone(), key.clone());
                let Ok(_permit) = worker.media_download_sem.acquire().await else {
                    return;
                };
                if session.has_changed().unwrap_or(true)
                    || worker.cache_epoch.load(Ordering::Acquire) != epoch
                {
                    return;
                }
                let path_res = match kind {
                    MediaKind::Image => {
                        if let Some(p) = worker.media.existing_image_path(&message_id) {
                            Ok(p)
                        } else {
                            let hydrate_res = tokio::select! {
                                biased;
                                _ = session.changed() => return,
                                r = worker.hydrate_raw_media_meta(&message_id) => r,
                            };
                            if let Err(err) = hydrate_res {
                                Err(err)
                            } else {
                                let dl_res = tokio::select! {
                                    biased;
                                    _ = session.changed() => return,
                                    r = worker.backend.download_image(&message_id) => r,
                                };
                                match dl_res {
                                    Ok(bytes) => {
                                        if session.has_changed().unwrap_or(true)
                                            || worker.cache_epoch.load(Ordering::Acquire) != epoch
                                        {
                                            return;
                                        }
                                        worker.media.save_image_bytes(&message_id, &bytes).await
                                    }
                                    Err(err) => Err(err),
                                }
                            }
                        }
                    }
                    MediaKind::VideoPreview => {
                        if let Some(p) = worker.media.existing_video_preview_path(&message_id) {
                            Ok(p)
                        } else {
                            let hydrate_res = tokio::select! {
                                biased;
                                _ = session.changed() => return,
                                r = worker.hydrate_raw_media_meta(&message_id) => r,
                            };
                            if let Err(err) = hydrate_res {
                                Err(err)
                            } else {
                                let dl_res = tokio::select! {
                                    biased;
                                    _ = session.changed() => return,
                                    r = worker.backend.download_media(&message_id, true) => r,
                                };
                                match dl_res {
                                    Ok(bytes) => {
                                        if session.has_changed().unwrap_or(true)
                                            || worker.cache_epoch.load(Ordering::Acquire) != epoch
                                        {
                                            return;
                                        }
                                        worker.media.save_video_preview(&message_id, &bytes).await
                                    }
                                    Err(err) => Err(err),
                                }
                            }
                        }
                    }
                    _ => return,
                };

                if session.has_changed().unwrap_or(true)
                    || worker.cache_epoch.load(Ordering::Acquire) != epoch
                {
                    return;
                }
                match path_res {
                    Ok(local_path) => {
                        let id_for_db = message_id.clone();
                        let path_for_db = local_path.clone();
                        let db_res = match kind {
                            MediaKind::Image => {
                                worker
                                    .with_store(move |s| {
                                        s.update_media_local_path(&id_for_db, &path_for_db)
                                    })
                                    .await
                            }
                            MediaKind::VideoPreview => {
                                worker
                                    .with_store(move |s| {
                                        s.update_video_preview_path(&id_for_db, &path_for_db)
                                    })
                                    .await
                            }
                            _ => Ok(()),
                        };
                        if let Err(err) = db_res {
                            warn!("Failed to persist prefetched media path for {message_id}: {err}");
                        }
                        if worker.cache_epoch.load(Ordering::Acquire) != epoch {
                            return;
                        }
                        worker.emit(BackendEvent::MediaReady { key, local_path });
                    }
                    Err(err) => {
                        warn!("Failed to prefetch {kind:?} for {message_id}: {err}");
                    }
                }
            });
        }

        UiCommand::DownloadMedia {
            message_id,
            kind,
            suggested_filename,
            open_after,
        } => {
            ctx.download(
                crate::domain::Attachment {
                    id: message_id,
                    kind,
                    filename: suggested_filename,
                },
                open_after,
            );
        }
        UiCommand::SaveMediaAs {
            message_id,
            kind,
            suggested_filename,
            cached_path,
        } => {
            ctx.save_media_as(
                crate::domain::Attachment {
                    id: message_id,
                    kind,
                    filename: suggested_filename,
                },
                cached_path,
            );
        }
        UiCommand::ClearMediaCache => {
            ctx.cache_epoch.fetch_add(1, Ordering::AcqRel);
            ctx.downloads.cancel_all();
            let paths = ctx.media.paths().clone();
            let worker = ctx.clone();
            let session = ctx.session.subscribe();
            tokio::spawn(async move {
                let clear_res = tokio::task::spawn_blocking(move || {
                    crate::ui::settings::clear_media_cache(&paths)
                })
                .await
                .context("clear media cache worker")
                .and_then(|r| r);
                if session.has_changed().unwrap_or(true) {
                    return;
                }
                if let Err(err) = worker.with_store(|s| s.clear_all_media_paths()).await {
                    warn!("Failed to clear persisted media paths after cache wipe: {err}");
                }
                if session.has_changed().unwrap_or(true) {
                    return;
                }
                match clear_res {
                    Ok(freed_bytes) => {
                        worker.emit(BackendEvent::MediaCacheCleared { freed_bytes });
                        worker.emit(BackendEvent::InfoToast(format!(
                            "ล้างแคชสื่อเรียบร้อยแล้ว ({})",
                            crate::ui::settings::format_bytes(freed_bytes)
                        )));
                    }
                    Err(err) => {
                        worker.emit(BackendEvent::MediaCacheCleared { freed_bytes: 0 });
                        worker.emit(BackendEvent::ErrorToast(format!(
                            "ไม่สามารถล้างแคชสื่อได้: {err}"
                        )));
                    }
                }
            });
        }
        UiCommand::CancelDownload(id) => ctx.downloads.cancel(&id),
        UiCommand::ForwardMessages {
            source,
            ids,
            recipients,
        } => ctx.forward(source, ids, recipients),
        UiCommand::ExportChat { chat_mid, format } => ctx.export(chat_mid, format),
        UiCommand::BrowseMessages { request, filter } => {
            let worker = ctx.clone();
            let session = ctx.session.subscribe();
            tokio::spawn(async move {
                let db = worker.db_path.clone();
                let result = tokio::task::spawn_blocking(move || {
                    SqliteStore::open_read_only(&db)?.browse_messages(&filter)
                })
                .await;
                if session.has_changed().unwrap_or(true) {
                    return;
                }
                let (messages, error) = match result.context("browse worker").and_then(|r| r) {
                    Ok(rows) => (rows, None),
                    Err(err) => (vec![], Some(err.to_string())),
                };
                worker.emit(BackendEvent::BrowseResults {
                    request,
                    messages,
                    error,
                });
            });
        }
        UiCommand::SearchLocal { query } => {
            match ctx.with_store(move |s| s.search_messages(&query, 30)).await {
                Ok(hits) => ctx.emit(BackendEvent::SearchResults(hits)),
                Err(err) => {
                    ctx.emit(BackendEvent::ErrorToast(format!(
                        "Local search failed: {err}"
                    )));
                }
            }
        }

        UiCommand::UpdateNotificationSound(mut cfg) => {
            cfg.volume = cfg.clamped_volume();
            let mut guard = match ctx.sound_config.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            *guard = cfg;
        }

        UiCommand::PlayTestNotificationSound { preset, volume } => {
            ctx.sound_player.play_test(preset, volume);
        }

        UiCommand::UpdateDesktopNotification(cfg) => {
            let mut guard = match ctx.desktop_notify_config.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            *guard = cfg;
        }

        UiCommand::PlayTestDesktopNotification => {
            let hide_preview = match ctx.desktop_notify_config.lock() {
                Ok(g) => g.hide_preview,
                Err(poisoned) => poisoned.into_inner().hide_preview,
            };
            let body = if hide_preview {
                "มีข้อความใหม่"
            } else {
                "การแจ้งเตือนเดสก์ท็อปพร้อมใช้งานแล้ว"
            };
            let worker = ctx.clone();
            tokio::spawn(async move {
                if !crate::media::notify::desktop_notifications_authorized() {
                    let opened = crate::media::notify::open_desktop_notification_settings();
                    let message = if opened {
                        "การแจ้งเตือนถูกปิดอยู่: เปิดการตั้งค่าระบบแล้ว กรุณาเปิดอนุญาต LINE_NUX"
                    } else {
                        "การแจ้งเตือนถูกปิดอยู่: กรุณาเปิดในการตั้งค่าระบบ > การแจ้งเตือน > LINE_NUX"
                    };
                    worker.emit(BackendEvent::ErrorToast(message.to_string()));
                    return;
                }
                match send_desktop_notification("LINE_NUX", body, None, None).await {
                    Ok(()) => {
                        worker.emit(BackendEvent::InfoToast(
                            "ส่งการแจ้งเตือนเดสก์ท็อปทดสอบแล้ว".to_string(),
                        ));
                    }
                    Err(err) => {
                        worker.emit(BackendEvent::ErrorToast(format!(
                            "ส่งการแจ้งเตือนเดสก์ท็อปไม่สำเร็จ: {err}"
                        )));
                    }
                }
            });
        }

        UiCommand::WindowFocusChanged(focused) => {
            ctx.window_focused.store(focused, Ordering::Relaxed);
            if focused && !ctx.concealed.load(Ordering::Acquire) {
                if let Some(mid) = active_chat_mid.clone() {
                    let mid_for_db = mid.clone();
                    match ctx
                        .with_store(move |s| {
                            let (unread, latest_id) =
                                s.get_chat_unread_and_latest_message_id(&mid_for_db)?;
                            if unread > 0 {
                                s.mark_chat_read(&mid_for_db)?;
                            }
                            Ok((unread, latest_id))
                        })
                        .await
                    {
                        Ok((unread, latest_id)) if unread > 0 => {
                            ctx.record_chat_mutation(&mid);
                            if let Some(last_id) = latest_id {
                                ctx.spawn_mark_chat_read(mid, last_id);
                            }
                            ctx.emit_cached_chats().await;
                        }
                        Ok(_) => {}
                        Err(err) => {
                            warn!("Failed to clear unread on window focus for {mid}: {err}");
                        }
                    }
                }
            }
        }

        UiCommand::SetChatMuted { chat_mid, muted } => {
            let worker = ctx.clone();
            let mut session = ctx.session.subscribe();
            tokio::spawn(async move {
                let mid_for_type = chat_mid.clone();
                let chat_type = match worker
                    .with_store(move |s| {
                        Ok(s.get_chat(&mid_for_type)?
                            .map(|c| c.chat_type)
                            .unwrap_or_else(|| {
                                if mid_for_type.starts_with('c') {
                                    ChatType::Group
                                } else if mid_for_type.starts_with('r') {
                                    ChatType::Room
                                } else {
                                    ChatType::User
                                }
                            }))
                    })
                    .await
                {
                    Ok(ct) => ct,
                    Err(err) => {
                        if !session.has_changed().unwrap_or(true) {
                            worker.emit(BackendEvent::ErrorToast(format!(
                                "ตั้งค่าเสียงแจ้งเตือนไม่สำเร็จ: {err}"
                            )));
                        }
                        return;
                    }
                };
                if session.has_changed().unwrap_or(true) {
                    return;
                }

                let res = tokio::select! {
                    biased;
                    _ = session.changed() => return,
                    r = worker.backend.set_chat_muted(&chat_mid, chat_type, muted) => r,
                };
                if session.has_changed().unwrap_or(true) {
                    return;
                }
                match res {
                    Ok(()) => {
                        worker.record_chat_mutation(&chat_mid);
                        let mid_for_db = chat_mid.clone();
                        if let Err(err) = worker
                            .with_store(move |s| s.set_chat_muted(&mid_for_db, muted))
                            .await
                        {
                            warn!("Failed to persist muted state for {chat_mid}: {err}");
                        }
                        if session.has_changed().unwrap_or(true) {
                            return;
                        }
                        worker.emit_cached_chats().await;
                        worker.emit(BackendEvent::InfoToast(if muted {
                            "ปิดเสียงแจ้งเตือนแชทนี้แล้ว".to_string()
                        } else {
                            "เปิดเสียงแจ้งเตือนแชทนี้แล้ว".to_string()
                        }));
                    }
                    Err(err) => {
                        worker.emit(BackendEvent::ErrorToast(format!(
                            "ตั้งค่าเสียงแจ้งเตือนไม่สำเร็จ: {err}"
                        )));
                    }
                }
            });
        }

        UiCommand::SetChatFavorite { chat_mid, favorite } => {
            let worker = ctx.clone();
            let mut session = ctx.session.subscribe();
            tokio::spawn(async move {
                let mid_for_type = chat_mid.clone();
                let chat_type = match worker
                    .with_store(move |s| {
                        Ok(s.get_chat(&mid_for_type)?
                            .map(|c| c.chat_type)
                            .unwrap_or_else(|| {
                                if mid_for_type.starts_with('c') {
                                    ChatType::Group
                                } else if mid_for_type.starts_with('r') {
                                    ChatType::Room
                                } else {
                                    ChatType::User
                                }
                            }))
                    })
                    .await
                {
                    Ok(ct) => ct,
                    Err(err) => {
                        if !session.has_changed().unwrap_or(true) {
                            worker.emit(BackendEvent::ErrorToast(format!(
                                "ปักหมุดแชทไม่สำเร็จ: {err}"
                            )));
                        }
                        return;
                    }
                };
                if session.has_changed().unwrap_or(true) {
                    return;
                }

                let res = tokio::select! {
                    biased;
                    _ = session.changed() => return,
                    r = worker.backend.set_chat_favorite(&chat_mid, chat_type, favorite) => r,
                };
                if session.has_changed().unwrap_or(true) {
                    return;
                }
                match res {
                    Ok(()) => {
                        worker.record_chat_mutation(&chat_mid);
                        let mid_for_db = chat_mid.clone();
                        if let Err(err) = worker
                            .with_store(move |s| s.set_chat_favorite(&mid_for_db, favorite))
                            .await
                        {
                            warn!("Failed to persist favorite state for {chat_mid}: {err}");
                        }
                        if session.has_changed().unwrap_or(true) {
                            return;
                        }
                        worker.emit_cached_chats().await;
                        worker.emit(BackendEvent::InfoToast(if favorite {
                            "ปักหมุดแชทไว้ด้านบนแล้ว".to_string()
                        } else {
                            "เลิกปักหมุดแชทแล้ว".to_string()
                        }));
                    }
                    Err(err) => {
                        worker.emit(BackendEvent::ErrorToast(format!(
                            "ปักหมุดแชทไม่สำเร็จ: {err}"
                        )));
                    }
                }
            });
        }

        UiCommand::MarkChatRead { chat_mid } => {
            ctx.record_chat_mutation(&chat_mid);
            let mid_for_db = chat_mid.clone();
            match ctx
                .with_store(move |s| {
                    let (_, latest_id) = s.get_chat_unread_and_latest_message_id(&mid_for_db)?;
                    s.mark_chat_read(&mid_for_db)?;
                    Ok(latest_id)
                })
                .await
            {
                Ok(latest_id) => {
                    if let Some(last_id) = latest_id {
                        ctx.spawn_mark_chat_read(chat_mid, last_id);
                    }
                    ctx.emit_cached_chats().await;
                }
                Err(err) => {
                    warn!("Failed to mark chat {chat_mid} read: {err}");
                }
            }
        }

        UiCommand::AnnounceMessage {
            chat_mid,
            message_id,
            text,
        } => {
            let worker = ctx.clone();
            let mut session = ctx.session.subscribe();
            tokio::spawn(async move {
                let res = tokio::select! {
                    biased;
                    _ = session.changed() => return,
                    r = worker.backend.announce_message(&chat_mid, &message_id, &text) => r,
                };
                if session.has_changed().unwrap_or(true) {
                    return;
                }
                match res {
                    Ok(()) => {
                        worker.spawn_fetch_announcements(chat_mid);
                        worker.emit(BackendEvent::InfoToast("ประกาศข้อความแล้ว".to_string()));
                    }
                    Err(err) => {
                        worker.emit(BackendEvent::ErrorToast(format!(
                            "ประกาศข้อความไม่สำเร็จ: {err}"
                        )));
                    }
                }
            });
        }

        UiCommand::RemoveAnnouncement {
            chat_mid,
            announcement_seq,
        } => {
            let worker = ctx.clone();
            let mut session = ctx.session.subscribe();
            tokio::spawn(async move {
                let res = tokio::select! {
                    biased;
                    _ = session.changed() => return,
                    r = worker.backend.remove_announcement(&chat_mid, announcement_seq) => r,
                };
                if session.has_changed().unwrap_or(true) {
                    return;
                }
                match res {
                    Ok(()) => {
                        worker.spawn_fetch_announcements(chat_mid);
                        worker.emit(BackendEvent::InfoToast("ลบประกาศแล้ว".to_string()));
                    }
                    Err(err) => {
                        worker.emit(BackendEvent::ErrorToast(format!(
                            "ลบประกาศไม่สำเร็จ: {err}"
                        )));
                    }
                }
            });
        }

        UiCommand::ReconnectNow => {
            let worker = ctx.clone();
            let mut session = ctx.session.subscribe();
            tokio::spawn(async move {
                let res = tokio::select! {
                    biased;
                    _ = session.changed() => return,
                    r = worker.backend.start_listening(worker.incoming_tx.clone()) => r,
                };
                if session.has_changed().unwrap_or(true) {
                    return;
                }
                match res {
                    Ok(()) => {
                        worker.emit(BackendEvent::InfoToast(
                            "เชื่อมต่อสตรีมข้อความใหม่แล้ว".to_string(),
                        ));
                    }
                    Err(err) => {
                        worker.emit(BackendEvent::ErrorToast(format!(
                            "เชื่อมต่อใหม่ไม่สำเร็จ: {err}"
                        )));
                    }
                }
            });
        }

        UiCommand::Logout => {
            ctx.abort_auth_task();
            ctx.login_gen.fetch_add(1, Ordering::AcqRel);
            ctx.authenticating.store(false, Ordering::Release);
            ctx.automation.reset();
            ctx.cache_epoch.fetch_add(1, Ordering::AcqRel);
            ctx.session.send_replace(());
            ctx.downloads.cancel_all();
            ctx.desktop_notifier.clear();
            *active_chat_mid = None;
            ctx.set_active_chat_mid(None);
            ctx.set_my_mid(None);
            match tokio::time::timeout(Duration::from_secs(10), ctx.backend.logout()).await {
                Ok(Ok(())) => {}
                Ok(Err(err)) => {
                    ctx.emit(BackendEvent::ErrorToast(format!(
                        "Logout warning: {err}"
                    )));
                }
                Err(_) => {
                    ctx.emit(BackendEvent::ErrorToast(
                        "Logout warning: server logout timed out".to_string(),
                    ));
                }
            }
            if let Err(err) = ctx.with_store(|s| s.clear_all()).await {
                ctx.emit(BackendEvent::ErrorToast(format!(
                    "Failed to clear local database: {err}"
                )));
            }
            ctx.emit(BackendEvent::AuthStateChanged(AuthState::LoggedOut));
            ctx.emit(BackendEvent::ChatsLoaded(Vec::new()));
        }
    }
}

async fn handle_protocol_event(
    ctx: &WorkerCtx,
    active_chat_mid: Option<&str>,
    event: ProtocolEvent,
) {
    match event {
        ProtocolEvent::Message(msg) => {
            let window_focused = ctx.window_focused.load(Ordering::Relaxed);
            let should_send_read = active_chat_mid == Some(msg.chat_mid.as_str())
                && window_focused
                && !ctx.concealed.load(Ordering::Acquire)
                && !msg.is_outgoing
                && !msg.is_unsent
                && !msg.id.is_empty();
            let read_chat_mid = msg.chat_mid.clone();
            let read_msg_id = msg.id.clone();

            handle_incoming_message(ctx, active_chat_mid, msg).await;

            if should_send_read {
                ctx.spawn_mark_chat_read(read_chat_mid, read_msg_id);
            }
        }
        ProtocolEvent::ReadReceipt(receipt) => {
            let chat_mid = receipt.chat_mid.clone();
            let to_save = receipt;
            if let Err(err) = ctx
                .with_store(move |s| s.upsert_read_receipt(&to_save))
                .await
            {
                warn!("Failed to persist incoming read receipt for {chat_mid}: {err}");
            }
            let mid_for_list = chat_mid.clone();
            match ctx
                .with_store(move |s| s.list_read_receipts(&mid_for_list))
                .await
            {
                Ok(receipts) => {
                    ctx.emit(BackendEvent::ReadReceiptsUpdated { chat_mid, receipts });
                }
                Err(err) => {
                    warn!("Failed to reload read receipts for {chat_mid}: {err}");
                }
            }
        }
        ProtocolEvent::ChatChecked { chat_mid, .. } => {
            ctx.record_chat_mutation(&chat_mid);
            let mid_for_read = chat_mid.clone();
            if let Err(err) = ctx
                .with_store(move |s| s.mark_chat_read(&mid_for_read))
                .await
            {
                warn!("Failed to mark chat {chat_mid} read from ChatChecked: {err}");
            }
            ctx.emit_cached_chats().await;
        }
        ProtocolEvent::ConnectionState(state) => {
            let online = matches!(state, crate::domain::ConnectionState::Connected);
            ctx.automation.connected(online);
            ctx.emit(BackendEvent::ConnectionStateChanged(state));
            if online {
                ctx.run_automation().await;
            }
        }
        ProtocolEvent::SyncRequired => {
            ctx.spawn_refresh_chats();
        }
        ProtocolEvent::MessageUnsent {
            chat_mid,
            message_id,
        } => {
            ctx.backend.evict_raw_media_meta(&message_id).await;
            let msg_id_for_db = message_id.clone();
            let (resolved_chat_mid, media_paths) = match ctx
                .with_store(move |s| s.mark_message_unsent_returning_media_paths(&msg_id_for_db))
                .await
            {
                Ok((Some(db_chat_mid), paths)) if chat_mid.trim().is_empty() => {
                    (db_chat_mid, paths)
                }
                Ok((_, paths)) => (chat_mid, paths),
                Err(err) => {
                    warn!("Failed to mark incoming unsent message {message_id}: {err}");
                    (chat_mid, Vec::new())
                }
            };
            if !media_paths.is_empty() {
                let cache_root = ctx.media.paths().cache_dir.clone();
                tokio::spawn(async move {
                    let canon_root = std::fs::canonicalize(&cache_root).unwrap_or(cache_root);
                    for path in media_paths {
                        let candidate =
                            std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
                        if candidate.starts_with(&canon_root) {
                            if let Err(err) = tokio::fs::remove_file(&candidate).await {
                                if err.kind() != std::io::ErrorKind::NotFound {
                                    warn!(
                                        "Failed to delete unsent cached media {}: {err}",
                                        candidate.display()
                                    );
                                }
                            }
                        }
                    }
                });
            }
            if let Some(account) = ctx.my_mid() {
                ctx.reload_automation(account).await;
            }
            ctx.emit(BackendEvent::MessageUnsent {
                chat_mid: resolved_chat_mid,
                message_id,
            });
            ctx.emit_cached_chats().await;
        }
        ProtocolEvent::MessageReaction {
            chat_mid,
            message_id,
            reactor_mid,
            reaction,
        } => {
            let msg_id_for_db = message_id.clone();
            let updated_at = now_ms();
            match ctx
                .with_store(move |s| {
                    match reaction {
                        Some(kind) => s.upsert_message_reaction(
                            &msg_id_for_db,
                            &reactor_mid,
                            kind,
                            updated_at,
                        )?,
                        None => s.remove_message_reaction(&msg_id_for_db, &reactor_mid)?,
                    }
                    let resolved_chat = match chat_mid {
                        Some(c) if !c.trim().is_empty() => Some(c),
                        _ => s.get_message_chat_mid(&msg_id_for_db)?,
                    };
                    let reactions = s.list_message_reactions(&msg_id_for_db)?;
                    Ok((resolved_chat, reactions))
                })
                .await
            {
                Ok((Some(resolved_chat_mid), reactions)) => {
                    ctx.emit(BackendEvent::MessageReactionsUpdated {
                        chat_mid: resolved_chat_mid,
                        message_id,
                        reactions,
                    });
                }
                Ok((None, _)) => {
                    debug!("Ignoring MessageReaction for unknown message {message_id}");
                }
                Err(err) => {
                    warn!("Failed to persist incoming reaction for {message_id}: {err}");
                }
            }
        }
    }
}

async fn handle_incoming_message(
    ctx: &WorkerCtx,
    active_chat_mid: Option<&str>,
    msg: ChatMessage,
) {
    let cache_ctx = ctx.clone();
    let msg = tokio::task::spawn_blocking(move || {
        let mut msg = msg;
        cache_ctx.restore_sent_image_path(&mut msg);
        msg
    })
    .await
    .unwrap_or_else(|err| {
        warn!("Failed to restore sent media path on incoming message: {err}");
        ChatMessage {
            id: String::new(),
            chat_mid: String::new(),
            sender_mid: String::new(),
            sender_name: None,
            is_outgoing: false,
            content: MessageContent::Unsupported("internal error".to_string()),
            created_at: 0,
            is_e2ee: false,
            reply_to_message_id: None,
            is_unsent: true,
            reactions: Vec::new(),
        }
    });
    if msg.chat_mid.is_empty() && msg.id.is_empty() {
        return;
    }
    let window_focused = ctx.window_focused.load(Ordering::Relaxed);
    let concealed = ctx.concealed.load(Ordering::Acquire);
    let viewing_this_chat =
        active_chat_mid == Some(msg.chat_mid.as_str()) && window_focused && !concealed;
    let should_increment_unread = !msg.is_outgoing && !msg.is_unsent && !viewing_this_chat;
    let chat_mid = msg.chat_mid.clone();
    let is_incoming_unsupported = matches!(msg.content, MessageContent::Unsupported(_));
    let mut to_save = msg.clone();

    let (effective_msg, existed_before, chat_name, chat_muted) = match ctx
        .with_store(move |s| {
            let existing = if !to_save.id.is_empty() {
                s.get_message_by_id(&to_save.id)?
            } else {
                None
            };
            let existed_before = existing.is_some();
            let preserved = match existing {
                Some(existing) if existing.is_unsent => Some(existing),
                Some(existing)
                    if is_incoming_unsupported
                        && !matches!(existing.content, MessageContent::Unsupported(_)) =>
                {
                    Some(existing)
                }
                Some(existing) => {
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
                    ) = (&existing.content, &mut to_save.content)
                    {
                        let mut merged = false;
                        if file_name.trim().is_empty() && !old_name.trim().is_empty() {
                            *file_name = old_name.clone();
                            merged = true;
                        }
                        if *file_size == 0 && *old_size > 0 {
                            *file_size = *old_size;
                            merged = true;
                        }
                        merged.then(|| to_save.clone())
                    } else {
                        None
                    }
                }
                None => None,
            };
            s.upsert_message(&to_save)?;
            if should_increment_unread && !existed_before {
                s.increment_unread(&chat_mid)?;
            }
            let chat = s.get_chat(&chat_mid)?;
            let chat_name = chat
                .as_ref()
                .map(|c| c.name.clone())
                .filter(|n| !n.trim().is_empty());
            let chat_muted = chat.as_ref().is_some_and(|c| c.is_muted);
            Ok((preserved, existed_before, chat_name, chat_muted))
        })
        .await
    {
        Ok((Some(existing), existed_before, chat_name, chat_muted)) => {
            (existing, existed_before, chat_name, chat_muted)
        }
        Ok((None, existed_before, chat_name, chat_muted)) => {
            (msg, existed_before, chat_name, chat_muted)
        }
        Err(err) => {
            warn!("Failed to persist incoming message: {err}");
            (msg, true, None, false)
        }
    };

    ctx.record_chat_mutation(&effective_msg.chat_mid);

    if !existed_before {
        ctx.reply_if_matched(&effective_msg).await;
    }
    if !ctx.concealed.load(Ordering::Acquire) && !ctx.automation.quiet() {
        let sound_cfg = match ctx.sound_config.lock() {
            Ok(g) => *g,
            Err(poisoned) => *poisoned.into_inner(),
        };
        ctx.sound_player.play_incoming(
            &sound_cfg,
            &effective_msg,
            active_chat_mid,
            existed_before,
            chat_muted,
        );

        let notify_cfg = match ctx.desktop_notify_config.lock() {
            Ok(g) => *g,
            Err(poisoned) => *poisoned.into_inner(),
        };
        ctx.desktop_notifier.notify_incoming(
            notify_cfg,
            chat_name,
            &effective_msg,
            active_chat_mid,
            window_focused,
            existed_before,
            chat_muted,
        );
    }
    if !effective_msg.is_unsent {
        ctx.persist_raw_media_metas(std::slice::from_ref(&effective_msg))
            .await;
        ctx.spawn_media_download_for_message(&effective_msg);
    }
    ctx.emit(BackendEvent::MessageReceived(effective_msg));
    ctx.emit_cached_chats().await;
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    use super::*;
    use crate::protocol::mock_backend::MockLineBackend;

    fn test_paths(tmp: &std::path::Path) -> AppPaths {
        AppPaths::from_base_dirs(tmp.join("data"), tmp.join("cache"), tmp.join("config"))
    }

    async fn login_for_test(bridge: &BridgeHandle) {
        bridge.send(UiCommand::StartQrLogin);
        assert!(
            wait_for_event(bridge, &mut vec![], Duration::from_secs(3), |events| events
                .iter()
                .any(|e| matches!(e,BackendEvent::ChatsLoaded(c) if !c.is_empty())))
            .await
        );
    }

    async fn wait_for_event<F>(
        bridge: &BridgeHandle,
        collected: &mut Vec<BackendEvent>,
        timeout: Duration,
        mut predicate: F,
    ) -> bool
    where
        F: FnMut(&[BackendEvent]) -> bool,
    {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            collected.extend(bridge.drain_events());
            if predicate(collected) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        collected.extend(bridge.drain_events());
        predicate(collected)
    }

    #[tokio::test]
    async fn unauthenticated_restore_cannot_show_legacy_chats() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let paths = test_paths(tmp.path());
        paths.ensure_dirs()?;
        SqliteStore::open(&paths.db_path)?;
        rusqlite::Connection::open(&paths.db_path)?.execute(
            "INSERT INTO chats(chat_mid,name) VALUES('old','private')", [],
        )?;
        let bridge = spawn_backend(
            &tokio::runtime::Handle::current(),
            Arc::new(MockLineBackend::new(true)),
            paths,
            Arc::new(|| {}),
        )?;
        bridge.send(UiCommand::RestoreSession);
        bridge.send(UiCommand::RefreshChats);
        let mut events = vec![];
        assert!(
            wait_for_event(&bridge, &mut events, Duration::from_secs(3), |events| {
                events.iter().any(|event| {
                    matches!(event, BackendEvent::AuthStateChanged(AuthState::LoggedOut))
                })
            })
            .await
        );
        assert!(!events
            .iter()
            .any(|event| matches!(event, BackendEvent::ChatsLoaded(_))));
        bridge.send(UiCommand::StartQrLogin);
        assert!(
            wait_for_event(&bridge, &mut events, Duration::from_secs(3), |events| {
                events.iter().any(|e| matches!(e, BackendEvent::ChatsLoaded(c) if c.len()==3))
            })
            .await
        );
        assert!(!events.iter().any(|e| {
            matches!(e, BackendEvent::ChatsLoaded(c) if c.iter().any(|chat| chat.chat_mid=="old"))
        }));
        Ok(())
    }

    #[tokio::test]
    async fn qr_login_loads_chats_and_persists_to_sqlite() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let paths = test_paths(tmp.path());
        let backend: Arc<dyn LineBackend> = Arc::new(MockLineBackend::new(true));
        let repaints = Arc::new(AtomicUsize::new(0));
        let repaint_clone = Arc::clone(&repaints);

        let bridge = spawn_backend(
            &tokio::runtime::Handle::current(),
            backend,
            paths.clone(),
            Arc::new(move || {
                repaint_clone.fetch_add(1, Ordering::Relaxed);
            }),
        )?;

        bridge.send(UiCommand::StartQrLogin);

        let mut events = Vec::new();
        let ready = wait_for_event(&bridge, &mut events, Duration::from_secs(3), |evts| {
            let logged_in = evts
                .iter()
                .any(|e| matches!(e, BackendEvent::AuthStateChanged(AuthState::LoggedIn { .. })));
            let chats_loaded = evts
                .iter()
                .any(|e| matches!(e, BackendEvent::ChatsLoaded(chats) if chats.len() == 3));
            logged_in && chats_loaded
        })
        .await;

        assert!(ready, "expected LoggedIn and 3 ChatsLoaded events, got {events:?}");
        assert!(events.iter().any(|e| matches!(
            e,
            BackendEvent::QrChallengeUpdated { url, pin: None } if url.contains("LINE-NUX")
        )));
        assert!(events.iter().any(|e| matches!(
            e,
            BackendEvent::AuthStateChanged(AuthState::WaitingForPinVerification(pin)) if pin == "482910"
        )));
        assert!(repaints.load(Ordering::Relaxed) > 0);

        // Verify persistence in SQLite.
        let store = SqliteStore::open(&paths.for_account("u_me_mock").db_path)?;
        let persisted = store.list_chats()?;
        assert_eq!(persisted.len(), 3);
        assert_eq!(persisted[0].chat_mid, "u_mint");

        Ok(())
    }

    #[tokio::test]
    async fn select_chat_send_text_receives_reply_and_searches_thai() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let paths = test_paths(tmp.path());
        let backend: Arc<dyn LineBackend> = Arc::new(MockLineBackend::new(true));

        let bridge = spawn_backend(
            &tokio::runtime::Handle::current(),
            backend,
            paths,
            Arc::new(|| {}),
        )?;

        bridge.send(UiCommand::StartQrLogin);
        let mut events = Vec::new();
        assert!(
            wait_for_event(&bridge, &mut events, Duration::from_secs(3), |evts| {
                evts.iter().any(|e| {
                    matches!(e, BackendEvent::ChatsLoaded(chats) if !chats.is_empty())
                })
            })
            .await
        );

        events.clear();
        bridge.send(UiCommand::SelectChat {
            chat_mid: "u_mint".to_string(),
        });
        assert!(
            wait_for_event(&bridge, &mut events, Duration::from_secs(3), |evts| {
                evts.iter().any(|e| {
                    matches!(
                        e,
                        BackendEvent::MessagesLoaded { chat_mid, messages, prepend: false }
                        if chat_mid == "u_mint" && messages.len() >= 4
                    )
                })
            })
            .await
        );

        // Trigger viewport lazy-prefetch for older mock image and verify it downloads and caches locally.
        bridge.send(UiCommand::PrefetchMedia {
            message_id: "mock_img_1".to_string(),
            kind: MediaKind::Image,
        });
        assert!(
            wait_for_event(&bridge, &mut events, Duration::from_secs(3), |evts| {
                evts.iter().any(|e| {
                    matches!(e, BackendEvent::MediaReady { key, local_path }
                        if key == "img:mock_img_1" && local_path.exists())
                })
            })
            .await
        );

        // Send a Thai message and wait for both outgoing echo and incoming auto-reply.
        events.clear();
        bridge.send(UiCommand::SendText {
            chat_mid: "u_mint".to_string(),
            text: "สั่งกาแฟเย็นแก้วหนึ่งครับ".to_string(),
            reply_to_message_id: None,
            mentions: Vec::new(),
        });

        let got_both = wait_for_event(&bridge, &mut events, Duration::from_secs(3), |evts| {
            let has_out = evts.iter().any(|e| {
                matches!(
                    e,
                    BackendEvent::MessageReceived(m)
                    if m.is_outgoing && matches!(&m.content, MessageContent::Text(t) if t.contains("กาแฟเย็น"))
                )
            });
            let has_reply = evts.iter().any(|e| {
                matches!(
                    e,
                    BackendEvent::MessageReceived(m)
                    if !m.is_outgoing && matches!(&m.content, MessageContent::Text(t) if t.contains("รับทราบครับ"))
                )
            });
            has_out && has_reply
        })
        .await;
        assert!(got_both, "expected outgoing and auto-reply messages, got {events:?}");

        // Search Thai substring via SQLite FTS5 trigram.
        events.clear();
        bridge.send(UiCommand::SearchLocal {
            query: "กาแฟเย็น".to_string(),
        });
        let found_search = wait_for_event(&bridge, &mut events, Duration::from_secs(3), |evts| {
            evts.iter().any(|e| {
                matches!(
                    e,
                    BackendEvent::SearchResults(hits)
                    if hits.iter().any(|h| h.chat_mid == "u_mint" && h.snippet.contains("กาแฟเย็น"))
                )
            })
        })
        .await;
        assert!(found_search, "expected Thai FTS5 search hit, got {events:?}");

        Ok(())
    }

    #[tokio::test]
    async fn logout_clears_database_and_emits_logged_out() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let paths = test_paths(tmp.path());
        let backend: Arc<dyn LineBackend> = Arc::new(MockLineBackend::new(true));

        let bridge = spawn_backend(
            &tokio::runtime::Handle::current(),
            backend,
            paths.clone(),
            Arc::new(|| {}),
        )?;

        bridge.send(UiCommand::StartQrLogin);
        let mut events = Vec::new();
        assert!(
            wait_for_event(&bridge, &mut events, Duration::from_secs(3), |evts| {
                evts.iter().any(|e| {
                    matches!(e, BackendEvent::ChatsLoaded(chats) if chats.len() == 3)
                })
            })
            .await
        );

        events.clear();
        bridge.send(UiCommand::Logout);

        let logged_out = wait_for_event(&bridge, &mut events, Duration::from_secs(3), |evts| {
            let state_ok = evts
                .iter()
                .any(|e| matches!(e, BackendEvent::AuthStateChanged(AuthState::LoggedOut)));
            let chats_cleared = evts
                .iter()
                .any(|e| matches!(e, BackendEvent::ChatsLoaded(chats) if chats.is_empty()));
            state_ok && chats_cleared
        })
        .await;
        assert!(
            logged_out,
            "expected LoggedOut and empty ChatsLoaded, got {events:?}"
        );

        let store = SqliteStore::open(&paths.for_account("u_me_mock").db_path)?;
        assert!(store.list_chats()?.is_empty());

        Ok(())
    }

    #[tokio::test]
    async fn prefetch_sticker_emits_media_ready_when_cached_on_disk() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let paths = test_paths(tmp.path());
        paths.ensure_dirs()?;

        let scoped = paths.for_account("u_me_mock");
        scoped.ensure_dirs()?;
        let cached_file = scoped.stickers_dir.join("1988.png");
        std::fs::write(&cached_file, b"\x89PNG\r\n\x1a\nmock")?;

        let backend: Arc<dyn LineBackend> = Arc::new(MockLineBackend::new(true));
        let bridge = spawn_backend(
            &tokio::runtime::Handle::current(),
            backend,
            paths,
            Arc::new(|| {}),
        )?;

        login_for_test(&bridge).await;
        bridge.send(UiCommand::PrefetchSticker {
            sticker_id: "1988".to_string(),
        });

        let mut events = Vec::new();
        let ready = wait_for_event(&bridge, &mut events, Duration::from_secs(2), |evts| {
            evts.iter().any(|e| {
                matches!(
                    e,
                    BackendEvent::MediaReady { key, local_path }
                    if key == "sticker:1988" && local_path == &cached_file
                )
            })
        })
        .await;
        assert!(ready, "expected MediaReady for cached sticker:1988, got {events:?}");

        Ok(())
    }

    #[tokio::test]
    async fn video_preview_auto_downloads_and_on_demand_media_download_persists() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let paths = test_paths(tmp.path());
        let backend: Arc<dyn LineBackend> = Arc::new(MockLineBackend::new(true));

        let bridge = spawn_backend(
            &tokio::runtime::Handle::current(),
            backend,
            paths.clone(),
            Arc::new(|| {}),
        )?;

        bridge.send(UiCommand::StartQrLogin);
        let mut events = Vec::new();
        assert!(
            wait_for_event(&bridge, &mut events, Duration::from_secs(3), |evts| {
                evts.iter()
                    .any(|e| matches!(e, BackendEvent::ChatsLoaded(chats) if !chats.is_empty()))
            })
            .await
        );

        events.clear();
        bridge.send(UiCommand::SelectChat {
            chat_mid: "u_mint".to_string(),
        });

        // Video thumbnail preview should auto-download while full video remains untouched.
        let got_vprev = wait_for_event(&bridge, &mut events, Duration::from_secs(3), |evts| {
            evts.iter().any(|e| {
                matches!(e, BackendEvent::MediaReady { key, local_path }
                    if key == "vprev:mock_video_1" && local_path.exists())
            })
        })
        .await;
        assert!(got_vprev, "expected MediaReady for vprev:mock_video_1, got {events:?}");
        assert!(!events.iter().any(|e| matches!(
            e,
            BackendEvent::MediaReady { key, .. } if key == "media:mock_video_1"
        )));

        // On-demand DownloadMedia fetches file and persists local_path.
        events.clear();
        bridge.send(UiCommand::SelectChat {
            chat_mid: "c_rust_th".to_string(),
        });
        assert!(
            wait_for_event(&bridge, &mut events, Duration::from_secs(3), |evts| {
                evts.iter().any(|e| matches!(
                    e,
                    BackendEvent::MessagesLoaded { chat_mid, .. } if chat_mid == "c_rust_th"
                ))
            })
            .await
        );

        events.clear();
        bridge.send(UiCommand::DownloadMedia {
            message_id: "mock_file_1".to_string(),
            kind: crate::domain::MediaKind::File,
            suggested_filename: Some("LINE_NUX_Guide.pdf".to_string()),
            open_after: false,
        });
        let got_file = wait_for_event(&bridge, &mut events, Duration::from_secs(3), |evts| {
            evts.iter().any(|e| {
                matches!(e, BackendEvent::MediaReady { key, local_path }
                    if key == "media:mock_file_1" && local_path.exists())
            })
        })
        .await;
        assert!(got_file, "expected MediaReady for media:mock_file_1, got {events:?}");

        Ok(())
    }

    #[tokio::test]
    async fn open_tabs_persist_and_restore_via_app_meta() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let paths = test_paths(tmp.path());
        let saved_json =
            r#"{"tabs":[{"chat_mid":"u_mint","pinned":true},{"chat_mid":"c_rust_th","pinned":false}],"active_chat_mid":"c_rust_th"}"#;

        {
            let backend: Arc<dyn LineBackend> = Arc::new(MockLineBackend::new(true));
            let bridge = spawn_backend(
                &tokio::runtime::Handle::current(),
                backend,
                paths.clone(),
                Arc::new(|| {}),
            )?;

            login_for_test(&bridge).await;
            bridge.send(UiCommand::SaveOpenTabs {
                json: saved_json.to_string(),
            });

            // Wait until the async worker writes the metadata into SQLite.
            let deadline = Instant::now() + Duration::from_secs(2);
            let mut stored = None;
            while Instant::now() < deadline {
                let store = SqliteStore::open(&paths.for_account("u_me_mock").db_path)?;
                if let Some(val) = store.get_meta(OPEN_TABS_META_KEY)? {
                    stored = Some(val);
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert_eq!(stored.as_deref(), Some(saved_json));
        }

        // Spawn a fresh backend pointing at the same AppPaths and trigger QR login.
        let fresh_backend: Arc<dyn LineBackend> = Arc::new(MockLineBackend::new(true));
        let fresh_bridge = spawn_backend(
            &tokio::runtime::Handle::current(),
            fresh_backend,
            paths,
            Arc::new(|| {}),
        )?;

        fresh_bridge.send(UiCommand::StartQrLogin);

        let mut events = Vec::new();
        let restored = wait_for_event(&fresh_bridge, &mut events, Duration::from_secs(3), |evts| {
            evts.iter().any(|e| {
                matches!(
                    e,
                    BackendEvent::OpenTabsRestored { json } if json == saved_json
                )
            })
        })
        .await;
        assert!(
            restored,
            "expected OpenTabsRestored with saved JSON, got {events:?}"
        );

        Ok(())
    }

    #[tokio::test]
    async fn sent_image_uses_cached_photo_immediately_and_after_reopening_chat() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let paths = test_paths(tmp.path());
        let scoped = paths.for_account("u_me_mock");
        let source = tmp.path().join("photo.png");
        let bytes = include_bytes!("../../packaging/line-nux.png");
        std::fs::write(&source, bytes)?;
        let bridge = spawn_backend(
            &tokio::runtime::Handle::current(),
            Arc::new(MockLineBackend::new(true)),
            paths,
            Arc::new(|| {}),
        )?;
        login_for_test(&bridge).await;
        bridge.send(UiCommand::SendImage {
            chat_mid: "u_mint".into(),
            file_path: source.clone(),
        });
        let mut events = vec![];
        let timeout = Duration::from_secs(3);
        assert!(
            wait_for_event(&bridge, &mut events, timeout, |events| {
                events.iter().any(|e| {
                    matches!(e, BackendEvent::MessageReceived(m)
                    if m.is_outgoing && matches!(m.content, MessageContent::Image { .. }))
                })
            })
            .await
        );
        let (id, cached) = events
            .iter()
            .find_map(|event| match event {
                BackendEvent::MessageReceived(m) if m.is_outgoing => match &m.content {
                    MessageContent::Image {
                        message_id,
                        local_path: Some(path),
                    } => Some((message_id.clone(), path.clone())),
                    _ => None,
                },
                _ => None,
            })
            .context("outgoing image lacks local path")?;
        assert!(cached.starts_with(scoped.images_dir));
        assert_eq!(std::fs::read(&cached)?, bytes.as_slice());
        std::fs::rename(&source, tmp.path().join("moved.png"))?;
        events.clear();
        bridge.send(UiCommand::SelectChat {
            chat_mid: "u_mint".into(),
        });
        assert!(
            wait_for_event(&bridge, &mut events, timeout, |events| {
                events
                    .iter()
                    .filter(|e| {
                        matches!(e, BackendEvent::MessagesLoaded { messages, .. }
                    if messages.iter().any(|m| m.id == id))
                    })
                    .count()
                    >= 2
            })
            .await
        );
        for event in events {
            if let BackendEvent::MessagesLoaded { messages, .. } = event {
                let image = messages
                    .iter()
                    .find(|m| m.id == id)
                    .context("missing image")?;
                assert!(
                    matches!(&image.content, MessageContent::Image { local_path: Some(path), .. }
                        if path == &cached && path.exists()),
                    "{image:?}"
                );
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn send_file_persists_to_sqlite_and_emits_message_and_media_ready() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let paths = test_paths(tmp.path());
        let src_file = tmp.path().join("project_report.pdf");
        let payload = b"%PDF-1.4\nLINE_NUX test report payload\n";
        std::fs::write(&src_file, payload)?;

        let backend: Arc<dyn LineBackend> = Arc::new(MockLineBackend::new(true));
        let bridge = spawn_backend(
            &tokio::runtime::Handle::current(),
            backend,
            paths.clone(),
            Arc::new(|| {}),
        )?;

        bridge.send(UiCommand::StartQrLogin);
        let mut events = Vec::new();
        assert!(
            wait_for_event(&bridge, &mut events, Duration::from_secs(3), |evts| {
                evts.iter()
                    .any(|e| matches!(e, BackendEvent::ChatsLoaded(chats) if !chats.is_empty()))
            })
            .await
        );

        events.clear();
        bridge.send(UiCommand::SendFile {
            chat_mid: "u_mint".to_string(),
            file_path: src_file.clone(),
        });

        let ok = wait_for_event(&bridge, &mut events, Duration::from_secs(3), |evts| {
            let has_sending_toast = evts
                .iter()
                .any(|e| matches!(e, BackendEvent::InfoToast(t) if t.contains("กำลังส่งไฟล์")));
            let has_sent_toast = evts
                .iter()
                .any(|e| matches!(e, BackendEvent::InfoToast(t) if t.contains("ส่งไฟล์แล้ว")));
            let has_msg = evts.iter().any(|e| {
                matches!(
                    e,
                    BackendEvent::MessageReceived(m)
                        if m.is_outgoing
                            && matches!(
                                &m.content,
                                MessageContent::File {
                                    file_name,
                                    file_size,
                                    local_path: Some(p),
                                    ..
                                } if file_name == "project_report.pdf"
                                    && *file_size == payload.len() as u64
                                    && p.starts_with(&paths.for_account("u_me_mock").files_dir)
                                    && p.exists()
                            )
                )
            });
            let has_media_ready = evts.iter().any(|e| {
                matches!(
                    e,
                    BackendEvent::MediaReady { key, local_path }
                        if key.starts_with("media:")
                            && local_path.starts_with(&paths.for_account("u_me_mock").files_dir)
                            && local_path.exists()
                )
            });
            has_sending_toast && has_sent_toast && has_msg && has_media_ready
        })
        .await;
        assert!(
            ok,
            "expected InfoToasts, MediaReady, and outgoing File MessageReceived, got {events:?}"
        );

        // Verify persisted in SQLite with cached local_path inside files_dir.
        let store = SqliteStore::open(&paths.for_account("u_me_mock").db_path)?;
        let msgs = store.list_messages_paged("u_mint", None, 20)?;
        let saved = msgs
            .iter()
            .find(|m| {
                m.is_outgoing
                    && matches!(
                        &m.content,
                        MessageContent::File { file_name, .. } if file_name == "project_report.pdf"
                    )
            })
            .context("outgoing file message should be persisted in SQLite")?;
        match &saved.content {
            MessageContent::File {
                file_size,
                local_path: Some(p),
                ..
            } => {
                assert_eq!(*file_size, payload.len() as u64);
                assert!(p.starts_with(&paths.for_account("u_me_mock").files_dir));
                assert_eq!(std::fs::read(p)?, payload);
            }
            other => anyhow::bail!("unexpected stored content: {other:?}"),
        }

        Ok(())
    }

    #[tokio::test]
    async fn send_attachments_batch_sends_multiple_files_and_images_in_order() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let paths = test_paths(tmp.path());
        let img_path = tmp.path().join("photo.png");
        std::fs::write(&img_path, b"\x89PNG\r\n\x1a\nmock-image-bytes")?;
        let file_a = tmp.path().join("a.pdf");
        std::fs::write(&file_a, b"%PDF-1.4\nA\n")?;
        let file_b = tmp.path().join("b.txt");
        std::fs::write(&file_b, b"hello")?;

        let backend: Arc<dyn LineBackend> = Arc::new(MockLineBackend::new(true));
        let bridge = spawn_backend(
            &tokio::runtime::Handle::current(),
            backend,
            paths.clone(),
            Arc::new(|| {}),
        )?;

        bridge.send(UiCommand::StartQrLogin);
        let mut events = Vec::new();
        assert!(
            wait_for_event(&bridge, &mut events, Duration::from_secs(3), |evts| {
                evts.iter()
                    .any(|e| matches!(e, BackendEvent::ChatsLoaded(chats) if !chats.is_empty()))
            })
            .await
        );

        events.clear();
        bridge.send(UiCommand::SendAttachments {
            chat_mid: "u_mint".to_string(),
            items: vec![
                OutgoingAttachment::Image(img_path.clone()),
                OutgoingAttachment::File(file_a.clone()),
                OutgoingAttachment::File(file_b.clone()),
            ],
        });

        let ok = wait_for_event(&bridge, &mut events, Duration::from_secs(5), |evts| {
            let outgoing: Vec<&ChatMessage> = evts
                .iter()
                .filter_map(|e| match e {
                    BackendEvent::MessageReceived(m) if m.is_outgoing => Some(m),
                    _ => None,
                })
                .collect();
            let has_done = evts.iter().any(|e| {
                matches!(e, BackendEvent::InfoToast(t) if t.contains("ส่งไฟล์แนบแล้ว 3 ไฟล์"))
            });
            outgoing.len() >= 3
                && has_done
                && matches!(outgoing[0].content, MessageContent::Image { .. })
                && matches!(
                    &outgoing[1].content,
                    MessageContent::File { file_name, .. } if file_name == "a.pdf"
                )
                && matches!(
                    &outgoing[2].content,
                    MessageContent::File { file_name, .. } if file_name == "b.txt"
                )
        })
        .await;
        assert!(ok, "expected ordered batch of 3 attachments, got {events:?}");

        let store = SqliteStore::open(&paths.for_account("u_me_mock").db_path)?;
        let msgs = store.list_messages_paged("u_mint", None, 20)?;
        let saved_outgoing = msgs
            .iter()
            .filter(|m| m.is_outgoing && !matches!(m.content, MessageContent::Text(_)))
            .count();
        assert!(saved_outgoing >= 3, "expected 3 persisted outgoing attachments");
        Ok(())
    }

    #[tokio::test]
    async fn refresh_sticker_packs_and_send_sticker_persists_outgoing_message() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let paths = test_paths(tmp.path());
        paths.ensure_dirs()?;
        // Pre-populate sticker 4 on disk so offline tests never hit the network.
        let scoped = paths.for_account("u_me_mock");
        scoped.ensure_dirs()?;
        let cached_file = scoped.stickers_dir.join("4.png");
        std::fs::write(&cached_file, b"\x89PNG\r\n\x1a\nmock")?;

        let backend: Arc<dyn LineBackend> = Arc::new(MockLineBackend::new(true));
        let bridge = spawn_backend(
            &tokio::runtime::Handle::current(),
            backend,
            paths.clone(),
            Arc::new(|| {}),
        )?;

        bridge.send(UiCommand::StartQrLogin);
        let mut events = Vec::new();
        assert!(
            wait_for_event(&bridge, &mut events, Duration::from_secs(3), |evts| {
                evts.iter()
                    .any(|e| matches!(e, BackendEvent::ChatsLoaded(chats) if !chats.is_empty()))
            })
            .await
        );

        events.clear();
        bridge.send(UiCommand::RefreshStickerPacks);
        let loaded = wait_for_event(&bridge, &mut events, Duration::from_secs(2), |evts| {
            evts.iter().any(|e| {
                matches!(
                    e,
                    BackendEvent::StickerPacksLoaded(packs)
                        if packs.len() >= 2 && packs[0].package_id == "1" && packs[1].package_id == "2"
                )
            })
        })
        .await;
        assert!(loaded, "expected StickerPacksLoaded with default packs, got {events:?}");

        events.clear();
        bridge.send(UiCommand::SendSticker {
            chat_mid: "u_mint".to_string(),
            package_id: "1".to_string(),
            sticker_id: "4".to_string(),
            version: "100".to_string(),
            stkopt: None,
        });

        let sent = wait_for_event(&bridge, &mut events, Duration::from_secs(3), |evts| {
            evts.iter().any(|e| {
                matches!(
                    e,
                    BackendEvent::MessageReceived(m)
                        if m.is_outgoing
                            && matches!(
                                &m.content,
                                MessageContent::Sticker { package_id, sticker_id, .. }
                                    if package_id == "1" && sticker_id == "4"
                            )
                )
            })
        })
        .await;
        assert!(
            sent,
            "expected outgoing Sticker MessageReceived, got {events:?}"
        );

        let store = SqliteStore::open(&paths.for_account("u_me_mock").db_path)?;
        let msgs = store.list_messages_paged("u_mint", None, 20)?;
        assert!(msgs.iter().any(|m| {
            m.is_outgoing
                && matches!(
                    &m.content,
                    MessageContent::Sticker { package_id, sticker_id, .. }
                        if package_id == "1" && sticker_id == "4"
                )
        }));

        Ok(())
    }

    #[tokio::test]
    async fn send_text_emits_read_receipts_updated_and_chat_checked_clears_unread() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let paths = test_paths(tmp.path());
        let mock = Arc::new(MockLineBackend::new(true));
        let backend: Arc<dyn LineBackend> = mock.clone();

        let bridge = spawn_backend(
            &tokio::runtime::Handle::current(),
            backend,
            paths.clone(),
            Arc::new(|| {}),
        )?;

        bridge.send(UiCommand::StartQrLogin);
        let mut events = Vec::new();
        assert!(
            wait_for_event(&bridge, &mut events, Duration::from_secs(3), |evts| {
                evts.iter()
                    .any(|e| matches!(e, BackendEvent::ChatsLoaded(chats) if chats.len() == 3))
            })
            .await
        );

        // (a) Select u_mint, send text -> mock emits ReadReceipt before reply -> ReadReceiptsUpdated
        events.clear();
        bridge.send(UiCommand::SelectChat {
            chat_mid: "u_mint".to_string(),
        });
        assert!(
            wait_for_event(&bridge, &mut events, Duration::from_secs(3), |evts| {
                evts.iter().any(|e| {
                    matches!(
                        e,
                        BackendEvent::MessagesLoaded { chat_mid, .. } if chat_mid == "u_mint"
                    )
                })
            })
            .await
        );

        events.clear();
        bridge.send(UiCommand::SendText {
            chat_mid: "u_mint".to_string(),
            text: "เช็คอ่านแล้วหน่อยครับ".to_string(),
            reply_to_message_id: None,
            mentions: Vec::new(),
        });

        let got_receipt = wait_for_event(&bridge, &mut events, Duration::from_secs(3), |evts| {
            evts.iter().any(|e| {
                matches!(
                    e,
                    BackendEvent::ReadReceiptsUpdated { chat_mid, receipts }
                    if chat_mid == "u_mint"
                        && receipts.iter().any(|r| {
                            r.reader_mid == "u_mint" && r.last_read_message_id.starts_with("mock_out_")
                        })
                )
            })
        })
        .await;
        assert!(
            got_receipt,
            "expected ReadReceiptsUpdated for outgoing mock message, got {events:?}"
        );

        // Verify persisted in SQLite
        let store = SqliteStore::open(&paths.for_account("u_me_mock").db_path)?;
        let saved_receipts = store.list_read_receipts("u_mint")?;
        assert!(saved_receipts
            .iter()
            .any(|r| r.reader_mid == "u_mint" && r.last_read_message_id.starts_with("mock_out_")));

        // (b) Inject ProtocolEvent::ChatChecked for c_rust_th (which has unread_count == 1) -> clears unread
        events.clear();
        mock.emit_protocol_event(ProtocolEvent::ChatChecked {
            chat_mid: "c_rust_th".to_string(),
            message_id: "mock_rust_event_2".to_string(),
        });

        let cleared = wait_for_event(&bridge, &mut events, Duration::from_secs(3), |evts| {
            evts.iter().any(|e| {
                matches!(
                    e,
                    BackendEvent::ChatsLoaded(chats)
                    if chats.iter().any(|c| c.chat_mid == "c_rust_th" && c.unread_count == 0)
                )
            })
        })
        .await;
        assert!(
            cleared,
            "expected ChatChecked to clear unread_count on c_rust_th, got {events:?}"
        );

        Ok(())
    }

    #[tokio::test]
    async fn reply_react_and_unsend_commands_persist_and_emit_events() -> Result<()> {
        use crate::domain::ReactionKind;

        let tmp = tempfile::tempdir()?;
        let paths = test_paths(tmp.path());
        let backend: Arc<dyn LineBackend> = Arc::new(MockLineBackend::new(true));

        let bridge = spawn_backend(
            &tokio::runtime::Handle::current(),
            backend,
            paths.clone(),
            Arc::new(|| {}),
        )?;

        bridge.send(UiCommand::StartQrLogin);
        let mut events = Vec::new();
        assert!(
            wait_for_event(&bridge, &mut events, Duration::from_secs(3), |evts| {
                evts.iter()
                    .any(|e| matches!(e, BackendEvent::ChatsLoaded(chats) if chats.len() == 3))
            })
            .await
        );

        events.clear();
        bridge.send(UiCommand::SelectChat {
            chat_mid: "u_mint".to_string(),
        });
        assert!(
            wait_for_event(&bridge, &mut events, Duration::from_secs(3), |evts| {
                evts.iter().any(|e| {
                    matches!(
                        e,
                        BackendEvent::MessagesLoaded { chat_mid, messages, .. }
                        if chat_mid == "u_mint" && messages.len() >= 4
                    )
                })
            })
            .await
        );

        // (a) Sending a reply preserves reply_to_message_id in event and SQLite
        events.clear();
        bridge.send(UiCommand::SendText {
            chat_mid: "u_mint".to_string(),
            text: "ตอบกลับข้อความแรกครับ".to_string(),
            reply_to_message_id: Some("mock_mint_1".to_string()),
            mentions: Vec::new(),
        });

        let got_reply = wait_for_event(&bridge, &mut events, Duration::from_secs(3), |evts| {
            evts.iter().any(|e| {
                matches!(
                    e,
                    BackendEvent::MessageReceived(m)
                    if m.is_outgoing && m.reply_to_message_id.as_deref() == Some("mock_mint_1")
                )
            })
        })
        .await;
        assert!(got_reply, "expected outgoing reply with reply_to_message_id, got {events:?}");

        let sent_msg_id = events
            .iter()
            .find_map(|e| match e {
                BackendEvent::MessageReceived(m)
                    if m.is_outgoing && m.reply_to_message_id.as_deref() == Some("mock_mint_1") =>
                {
                    Some(m.id.clone())
                }
                _ => None,
            })
            .context("sent reply message id should be present")?;

        // (b) ReactMessage sets and cancels reaction
        events.clear();
        bridge.send(UiCommand::ReactMessage {
            chat_mid: "u_mint".to_string(),
            message_id: sent_msg_id.clone(),
            reaction: Some(ReactionKind::Fun),
        });
        let reacted = wait_for_event(&bridge, &mut events, Duration::from_secs(3), |evts| {
            evts.iter().any(|e| {
                matches!(
                    e,
                    BackendEvent::MessageReactionsUpdated { chat_mid, message_id, reactions }
                    if chat_mid == "u_mint"
                        && message_id == &sent_msg_id
                        && reactions.iter().any(|r| r.kind == ReactionKind::Fun)
                )
            })
        })
        .await;
        assert!(reacted, "expected MessageReactionsUpdated with Fun, got {events:?}");

        events.clear();
        bridge.send(UiCommand::ReactMessage {
            chat_mid: "u_mint".to_string(),
            message_id: sent_msg_id.clone(),
            reaction: None,
        });
        let canceled = wait_for_event(&bridge, &mut events, Duration::from_secs(3), |evts| {
            evts.iter().any(|e| {
                matches!(
                    e,
                    BackendEvent::MessageReactionsUpdated { chat_mid, message_id, reactions }
                    if chat_mid == "u_mint" && message_id == &sent_msg_id && reactions.is_empty()
                )
            })
        })
        .await;
        assert!(canceled, "expected MessageReactionsUpdated with empty reactions, got {events:?}");

        // (c) UnsendMessage marks message unsent in SQLite and emits MessageUnsent
        events.clear();
        bridge.send(UiCommand::UnsendMessage {
            chat_mid: "u_mint".to_string(),
            message_id: sent_msg_id.clone(),
        });
        let unsent = wait_for_event(&bridge, &mut events, Duration::from_secs(3), |evts| {
            evts.iter().any(|e| {
                matches!(
                    e,
                    BackendEvent::MessageUnsent { chat_mid, message_id }
                    if chat_mid == "u_mint" && message_id == &sent_msg_id
                )
            })
        })
        .await;
        assert!(unsent, "expected MessageUnsent event, got {events:?}");

        let store = SqliteStore::open(&paths.for_account("u_me_mock").db_path)?;
        let stored = store
            .get_message_by_id(&sent_msg_id)?
            .context("unsent message tombstone should exist")?;
        assert!(stored.is_unsent);
        assert_eq!(stored.reply_to_message_id.as_deref(), Some("mock_mint_1"));

        Ok(())
    }

    #[tokio::test]
    async fn unfocused_window_increments_unread_on_active_chat_and_refocus_clears_it() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let paths = test_paths(tmp.path());
        let mock = Arc::new(MockLineBackend::new(true));
        let backend: Arc<dyn LineBackend> = mock.clone();

        let bridge = spawn_backend(
            &tokio::runtime::Handle::current(),
            backend,
            paths,
            Arc::new(|| {}),
        )?;

        // Disable OS notifications during automated test runs so no popup spawns on host desktop.
        bridge.send(UiCommand::UpdateDesktopNotification(
            DesktopNotificationConfig {
                enabled: false,
                hide_preview: false,
                mute_active_chat: true,
            },
        ));

        bridge.send(UiCommand::StartQrLogin);
        let mut events = Vec::new();
        assert!(
            wait_for_event(&bridge, &mut events, Duration::from_secs(3), |evts| {
                evts.iter()
                    .any(|e| matches!(e, BackendEvent::ChatsLoaded(chats) if chats.len() == 3))
            })
            .await
        );

        // Select u_mint (clears unread to 0)
        events.clear();
        bridge.send(UiCommand::SelectChat {
            chat_mid: "u_mint".to_string(),
        });
        assert!(
            wait_for_event(&bridge, &mut events, Duration::from_secs(3), |evts| {
                evts.iter().any(|e| {
                    matches!(
                        e,
                        BackendEvent::MessagesLoaded { chat_mid, .. } if chat_mid == "u_mint"
                    )
                })
            })
            .await
        );

        // Window loses focus, then an incoming message arrives on the active chat u_mint
        events.clear();
        bridge.send(UiCommand::WindowFocusChanged(false));
        tokio::time::sleep(Duration::from_millis(30)).await;

        mock.emit_protocol_event(ProtocolEvent::Message(ChatMessage {
            id: "unfocused_in_1".to_string(),
            chat_mid: "u_mint".to_string(),
            sender_mid: "u_mint".to_string(),
            sender_name: Some("น้องมิ้นท์".to_string()),
            is_outgoing: false,
            content: MessageContent::Text("ข้อความตอนหน้าต่างอยู่เบื้องหลัง".to_string()),
            created_at: now_ms(),
            is_e2ee: true,
            reply_to_message_id: None,
            is_unsent: false,
            reactions: Vec::new(),
        }));

        let incremented = wait_for_event(&bridge, &mut events, Duration::from_secs(3), |evts| {
            evts.iter().any(|e| {
                matches!(
                    e,
                    BackendEvent::ChatsLoaded(chats)
                    if chats.iter().any(|c| c.chat_mid == "u_mint" && c.unread_count >= 1)
                )
            })
        })
        .await;
        assert!(
            incremented,
            "expected unread_count >= 1 when unfocused active chat receives message, got {events:?}"
        );

        // Window regains focus -> unread_count on active chat u_mint clears to 0
        events.clear();
        bridge.send(UiCommand::WindowFocusChanged(true));
        let cleared = wait_for_event(&bridge, &mut events, Duration::from_secs(3), |evts| {
            evts.iter().any(|e| {
                matches!(
                    e,
                    BackendEvent::ChatsLoaded(chats)
                    if chats.iter().any(|c| c.chat_mid == "u_mint" && c.unread_count == 0)
                )
            })
        })
        .await;
        assert!(
            cleared,
            "expected WindowFocusChanged(true) to clear unread_count on active chat, got {events:?}"
        );

        Ok(())
    }

    #[tokio::test]
    async fn mute_favorite_mark_read_and_announcements_commands_work_end_to_end() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let paths = test_paths(tmp.path());
        let backend: Arc<dyn LineBackend> = Arc::new(MockLineBackend::new(true));

        let bridge = spawn_backend(
            &tokio::runtime::Handle::current(),
            backend,
            paths,
            Arc::new(|| {}),
        )?;

        bridge.send(UiCommand::StartQrLogin);
        let mut events = Vec::new();
        assert!(
            wait_for_event(&bridge, &mut events, Duration::from_secs(3), |evts| {
                evts.iter()
                    .any(|e| matches!(e, BackendEvent::ChatsLoaded(chats) if chats.len() == 3))
            })
            .await
        );

        // 1. SetChatMuted + SetChatFavorite on u_alice
        events.clear();
        bridge.send(UiCommand::SetChatMuted {
            chat_mid: "u_alice".to_string(),
            muted: true,
        });
        bridge.send(UiCommand::SetChatFavorite {
            chat_mid: "u_alice".to_string(),
            favorite: true,
        });

        let updated = wait_for_event(&bridge, &mut events, Duration::from_secs(3), |evts| {
            evts.iter().any(|e| {
                matches!(
                    e,
                    BackendEvent::ChatsLoaded(chats)
                    if chats.iter().any(|c| c.chat_mid == "u_alice" && c.is_muted && c.is_favorite)
                )
            })
        })
        .await;
        assert!(updated, "expected u_alice to be muted and favorited, got {events:?}");

        // 2. MarkChatRead clears unread_count on c_rust_th
        events.clear();
        bridge.send(UiCommand::MarkChatRead {
            chat_mid: "c_rust_th".to_string(),
        });
        let read_ok = wait_for_event(&bridge, &mut events, Duration::from_secs(3), |evts| {
            evts.iter().any(|e| {
                matches!(
                    e,
                    BackendEvent::ChatsLoaded(chats)
                    if chats.iter().any(|c| c.chat_mid == "c_rust_th" && c.unread_count == 0)
                )
            })
        })
        .await;
        assert!(read_ok, "expected MarkChatRead to clear unread_count, got {events:?}");

        // 3. AnnounceMessage adds announcement and emits AnnouncementsLoaded
        events.clear();
        bridge.send(UiCommand::AnnounceMessage {
            chat_mid: "c_rust_th".to_string(),
            message_id: "mock_rust_2".to_string(),
            text: "ประกาศทดสอบ v0.2.0".to_string(),
        });
        let announced = wait_for_event(&bridge, &mut events, Duration::from_secs(3), |evts| {
            evts.iter().any(|e| {
                matches!(
                    e,
                    BackendEvent::AnnouncementsLoaded { chat_mid, announcements }
                    if chat_mid == "c_rust_th"
                        && announcements.iter().any(|a| a.text == "ประกาศทดสอบ v0.2.0")
                )
            })
        })
        .await;
        assert!(announced, "expected AnnouncementsLoaded with new announcement, got {events:?}");

        let new_seq = events
            .iter()
            .find_map(|e| match e {
                BackendEvent::AnnouncementsLoaded {
                    chat_mid,
                    announcements,
                } if chat_mid == "c_rust_th" => announcements
                    .iter()
                    .find(|a| a.text == "ประกาศทดสอบ v0.2.0")
                    .map(|a| a.seq),
                _ => None,
            })
            .context("new announcement seq should be present")?;

        // 4. RemoveAnnouncement removes it and reloads
        events.clear();
        bridge.send(UiCommand::RemoveAnnouncement {
            chat_mid: "c_rust_th".to_string(),
            announcement_seq: new_seq,
        });
        let removed = wait_for_event(&bridge, &mut events, Duration::from_secs(3), |evts| {
            evts.iter().any(|e| {
                matches!(
                    e,
                    BackendEvent::AnnouncementsLoaded { chat_mid, announcements }
                    if chat_mid == "c_rust_th"
                        && !announcements.iter().any(|a| a.seq == new_seq)
                )
            })
        })
        .await;
        assert!(removed, "expected RemoveAnnouncement to remove seq {new_seq}, got {events:?}");

        Ok(())
    }

    #[test]
    fn select_tail_for_prefetch_slices_newest_messages() {
        let empty: Vec<ChatMessage> = Vec::new();
        assert!(select_tail_for_prefetch(&empty, 8).is_empty());

        let msgs: Vec<ChatMessage> = (0..12)
            .map(|i| ChatMessage {
                id: format!("m_{i}"),
                chat_mid: "c_1".to_string(),
                sender_mid: "u_1".to_string(),
                sender_name: None,
                is_outgoing: false,
                content: MessageContent::Text(format!("msg {i}")),
                created_at: i as i64 * 1000,
                is_e2ee: false,
                reply_to_message_id: None,
                is_unsent: false,
                reactions: Vec::new(),
            })
            .collect();

        assert_eq!(select_tail_for_prefetch(&msgs[..3], 8).len(), 3);
        let tail = select_tail_for_prefetch(&msgs, LAZY_TAIL_PREFETCH_COUNT);
        assert_eq!(tail.len(), LAZY_TAIL_PREFETCH_COUNT);
        assert_eq!(tail[0].id, "m_4");
        assert_eq!(tail[7].id, "m_11");
        assert!(select_tail_for_prefetch(&msgs, 0).is_empty());
    }

    #[tokio::test]
    async fn prefetch_media_downloads_image_and_video_preview_on_demand() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let paths = test_paths(tmp.path());
        let backend: Arc<dyn LineBackend> = Arc::new(MockLineBackend::new(true));

        let bridge = spawn_backend(
            &tokio::runtime::Handle::current(),
            backend,
            paths,
            Arc::new(|| {}),
        )?;

        bridge.send(UiCommand::StartQrLogin);
        let mut events = Vec::new();
        assert!(
            wait_for_event(&bridge, &mut events, Duration::from_secs(3), |evts| {
                evts.iter()
                    .any(|e| matches!(e, BackendEvent::ChatsLoaded(chats) if !chats.is_empty()))
            })
            .await
        );

        events.clear();
        bridge.send(UiCommand::PrefetchMedia {
            message_id: "lazy_img_99".to_string(),
            kind: MediaKind::Image,
        });
        bridge.send(UiCommand::PrefetchMedia {
            message_id: "lazy_vid_99".to_string(),
            kind: MediaKind::VideoPreview,
        });

        let ready = wait_for_event(&bridge, &mut events, Duration::from_secs(3), |evts| {
            let has_img = evts.iter().any(|e| {
                matches!(
                    e,
                    BackendEvent::MediaReady { key, local_path }
                    if key == "img:lazy_img_99" && local_path.exists()
                )
            });
            let has_vprev = evts.iter().any(|e| {
                matches!(
                    e,
                    BackendEvent::MediaReady { key, local_path }
                    if key == "vprev:lazy_vid_99" && local_path.exists()
                )
            });
            has_img && has_vprev
        })
        .await;
        assert!(
            ready,
            "expected MediaReady for both prefetched image and video preview, got {events:?}"
        );

        Ok(())
    }

    #[tokio::test]
    async fn retry_failed_reply_once_and_keep_newer_draft() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let paths = test_paths(tmp.path());
        let backend = Arc::new(MockLineBackend::new(true));
        backend.fail_next_text.store(true, Ordering::SeqCst);
        let bridge = spawn_backend(
            &tokio::runtime::Handle::current(),
            backend,
            paths.clone(),
            Arc::new(|| {}),
        )?;
        let mut events = Vec::new();
        let timeout = Duration::from_secs(3);
        bridge.send(UiCommand::StartQrLogin);
        assert!(
            wait_for_event(&bridge, &mut events, timeout, |events| events.iter().any(
                |e| matches!(
                    e,
                    BackendEvent::AuthStateChanged(AuthState::LoggedIn { .. })
                )
            ))
            .await
        );
        let mid = "u_mint".to_owned();
        bridge.send(UiCommand::SendText {
            chat_mid: mid.clone(),
            text: "ทดสอบ".into(),
            reply_to_message_id: Some("mock_mint_1".into()),
            mentions: Vec::new(),
        });
        bridge.send(UiCommand::SaveDraft {
            chat_mid: mid.clone(),
            text: "ถัดไป".into(),
        });
        assert!(
            wait_for_event(&bridge, &mut events, timeout, |events| events.iter().any(
                |e| matches!(e,BackendEvent::OutboxUpdated(item) if !item.sending)
            ))
            .await
        );
        let id = events
            .iter()
            .find_map(|e| match e {
                BackendEvent::OutboxUpdated(item) => Some(item.id),
                _ => None,
            })
            .unwrap();
        bridge.send(UiCommand::RetryText(id));
        bridge.send(UiCommand::RetryText(id));
        assert!(
            wait_for_event(&bridge, &mut events, timeout, |events| events
                .iter()
                .any(|e| matches!(e,BackendEvent::OutboxRemoved(key) if *key == id)))
            .await
        );
        let s = SqliteStore::open(&paths.for_account("u_me_mock").db_path)?;
        assert_eq!(s.drafts("u_me_mock")?, vec![(mid.clone(), "ถัดไป".into())]);
        let messages = s.list_messages_paged(&mid, None, 50)?;
        let sent: Vec<_> = messages.iter().filter(|m| m.is_outgoing).collect();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].reply_to_message_id.as_deref(), Some("mock_mint_1"));
        assert!(s.recover_outbox("u_me_mock")?.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn cancel_download_then_retry_without_duplicate_transfer() -> Result<()> {
        use crate::domain::DownloadState;
        let tmp = tempfile::tempdir()?;
        let paths = test_paths(tmp.path());
        let backend = Arc::new(MockLineBackend::new(true));
        backend.pause_downloads.store(true, Ordering::SeqCst);
        let bridge = spawn_backend(
            &tokio::runtime::Handle::current(),
            backend.clone(),
            paths,
            Arc::new(|| {}),
        )?;
        login_for_test(&bridge).await;
        let cmd = UiCommand::DownloadMedia {
            message_id: "mock_file_1".into(),
            kind: MediaKind::File,
            suggested_filename: Some("file.txt".into()),
            open_after: false,
        };
        let mut events = vec![];
        let delay = Duration::from_secs(3);
        bridge.send(cmd.clone());
        bridge.send(cmd.clone());
        assert!(
            wait_for_event(&bridge, &mut events, delay, |es| es.iter().any(
                |e| matches!(
                    e,
                    BackendEvent::DownloadChanged {
                        state: DownloadState::Downloading,
                        ..
                    }
                )
            ))
            .await
        );
        bridge.send(UiCommand::CancelDownload("mock_file_1".into()));
        assert!(
            wait_for_event(&bridge, &mut events, delay, |es| es.iter().any(
                |e| matches!(
                    e,
                    BackendEvent::DownloadChanged {
                        state: DownloadState::Cancelled,
                        ..
                    }
                )
            ))
            .await
        );
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(
                    e,
                    BackendEvent::DownloadChanged {
                        state: DownloadState::Queued,
                        ..
                    }
                ))
                .count(),
            1
        );
        backend.pause_downloads.store(false, Ordering::SeqCst);
        bridge.send(cmd);
        assert!(wait_for_event(&bridge,&mut events,delay,|es|es.iter().any(|e|matches!(e,BackendEvent::DownloadChanged{state:DownloadState::Completed(path),..} if path.is_file()))).await);
        Ok(())
    }

    #[tokio::test]
    async fn forward_in_order_once_per_destination_preserves_drafts() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let paths = test_paths(tmp.path());
        let backend = Arc::new(MockLineBackend::new(true));
        let bridge = spawn_backend(
            &tokio::runtime::Handle::current(),
            backend,
            paths.clone(),
            Arc::new(|| {}),
        )?;
        let mut events = vec![];
        let delay = Duration::from_secs(3);
        bridge.send(UiCommand::StartQrLogin);
        assert!(
            wait_for_event(&bridge, &mut events, delay, |es| es.iter().any(
                |e| matches!(e,BackendEvent::ChatsLoaded(chats) if !chats.is_empty())
            ))
            .await
        );
        let mut store = SqliteStore::open(&paths.for_account("u_me_mock").db_path)?;
        store.save_draft("u_me_mock", "u_alice", "draft")?;
        let source = "u_mint";
        for (id, content) in [
            ("t", MessageContent::Text("สวัสดี".into())),
            (
                "mock_file_1",
                MessageContent::File {
                    message_id: "mock_file_1".into(),
                    file_name: "test.pdf".into(),
                    file_size: 12,
                    local_path: None,
                },
            ),
            ("gone", MessageContent::Text("removed".into())),
        ] {
            store.upsert_message(&ChatMessage {
                id: id.into(),
                chat_mid: source.into(),
                sender_mid: source.into(),
                sender_name: None,
                is_outgoing: false,
                content,
                created_at: 1,
                is_e2ee: false,
                reply_to_message_id: None,
                is_unsent: false,
                reactions: vec![],
            })?;
        }
        store.mark_message_unsent("gone")?;
        bridge.send(UiCommand::ForwardMessages {
            source: source.into(),
            ids: vec!["t".into(), "mock_file_1".into(), "t".into(), "gone".into()],
            recipients: vec![
                "u_alice".into(),
                "u_alice".into(),
                "c_rust_th".into(),
                source.into(),
            ],
        });
        assert!(
            wait_for_event(&bridge, &mut events, delay, |es| es.iter().any(
                |e| matches!(e,BackendEvent::ForwardFinished{sent:4,failed} if failed.len()==2)
            ))
            .await
        );
        for room in ["u_alice", "c_rust_th"] {
            let sent = events
                .iter()
                .filter_map(|e| match e {
                    BackendEvent::MessageReceived(m) if m.is_outgoing && m.chat_mid == room => {
                        Some(&m.content)
                    }
                    _ => None,
                })
                .collect::<Vec<_>>();
            assert_eq!(sent.len(), 2);
            assert!(matches!(sent[0],MessageContent::Text(t) if t=="สวัสดี"));
            assert!(matches!(sent[1],MessageContent::File{file_name,..} if file_name=="test.pdf"));
        }
        assert_eq!(store.drafts("u_me_mock")?[0].1, "draft");
        Ok(())
    }

    #[tokio::test]
    async fn automation_mock_reconnect_drains_offline_and_replies_to_keyword() -> Result<()> {
        use crate::domain::{
            automation::{Change, QuietHours, ReplyRule},
            ConnectionState,
        };
        let tmp = tempfile::tempdir()?;
        let mock = Arc::new(MockLineBackend::new(true));
        let bridge = spawn_backend(
            &tokio::runtime::Handle::current(),
            mock.clone(),
            test_paths(tmp.path()),
            Arc::new(|| {}),
        )?;
        let mut events = vec![];
        let delay = Duration::from_secs(3);
        bridge.send(UiCommand::StartQrLogin);
        assert!(
            wait_for_event(&bridge, &mut events, delay, |es| es.iter().any(
                |e| matches!(
                    e,
                    BackendEvent::ConnectionStateChanged(ConnectionState::Connected)
                )
            ) && es.iter().any(
                |e| matches!(e,BackendEvent::ChatsLoaded(chats) if chats.len()==3)
            ))
            .await
        );
        events.clear();
        mock.emit_protocol_event(ProtocolEvent::ConnectionState(
            ConnectionState::Disconnected("mock".into()),
        ));
        assert!(
            wait_for_event(&bridge, &mut events, delay, |es| es.iter().any(
                |e| matches!(
                    e,
                    BackendEvent::ConnectionStateChanged(ConnectionState::Disconnected(_))
                )
            ))
            .await
        );
        bridge.send(UiCommand::SendText {
            chat_mid: "u_mint".into(),
            text: "queued".into(),
            reply_to_message_id: None,
            mentions: Vec::new(),
        });
        assert!(
            wait_for_event(&bridge, &mut events, delay, |es| es.iter().any(
                |e| matches!(e,BackendEvent::AutomationLoaded(data) if data.jobs.len()==1)
            ))
            .await
        );
        assert!(!events
            .iter()
            .any(|e| matches!(e, BackendEvent::OutboxUpdated(_))));
        mock.emit_protocol_event(ProtocolEvent::ConnectionState(ConnectionState::Connected));
        assert!(wait_for_event(&bridge,&mut events,delay,|es|es.iter().any(|e|matches!(e,BackendEvent::MessageReceived(m) if m.is_outgoing && m.content.preview_text()=="queued"))).await);
        events.clear();
        bridge.send(UiCommand::Automation(Change::Quiet(QuietHours {
            now: true,
            period: None,
        })));
        bridge.send(UiCommand::Automation(Change::Reply {
            chat_mid: "u_mint".into(),
            rule: Some(ReplyRule {
                keyword: "trigger".into(),
                text: "away".into(),
            }),
        }));
        assert!(wait_for_event(&bridge,&mut events,delay,|es|es.iter().any(|e|matches!(e,BackendEvent::AutomationLoaded(data) if data.prefs.quiet.active() && data.prefs.rules.len()==1))).await);
        mock.emit_protocol_event(ProtocolEvent::Message(ChatMessage {
            id: "auto_in".into(),
            chat_mid: "u_mint".into(),
            sender_mid: "u_mint".into(),
            sender_name: None,
            is_outgoing: false,
            content: MessageContent::Text("trigger".into()),
            created_at: now_ms(),
            is_e2ee: true,
            reply_to_message_id: None,
            is_unsent: false,
            reactions: vec![],
        }));
        assert!(wait_for_event(&bridge,&mut events,delay,|es|es.iter().any(|e|matches!(e,BackendEvent::MessageReceived(m) if m.is_outgoing && m.content.preview_text()=="away"))).await);
        events.clear();
        let due = now_ms() + 500;
        bridge.send(UiCommand::Automation(Change::Remind {
            chat_mid: "u_mint".into(),
            message_id: "auto_in".into(),
            due,
        }));
        bridge.send(UiCommand::Automation(Change::Schedule {
            chat_mid: "u_mint".into(),
            body: "timed".into(),
            due,
        }));
        // During quiet hours, scheduled sends still run, while due reminders stay deferred (unfired)
        // and no RemindersDue is emitted until quiet hours end.
        let completed = wait_for_event(&bridge, &mut events, delay, |es| {
            es.iter().any(|e| {
                matches!(e, BackendEvent::MessageReceived(m) if m.is_outgoing && m.content.preview_text() == "timed")
            })
        }).await;
        assert!(completed, "{events:?}");
        assert!(!events.iter().any(|e| matches!(e, BackendEvent::RemindersDue(_))));
        // Disable quiet hours: the deferred reminder must now fire and emit RemindersDue(1).
        events.clear();
        bridge.send(UiCommand::Automation(Change::Quiet(QuietHours {
            now: false,
            period: None,
        })));
        let fired_after_quiet = wait_for_event(&bridge, &mut events, delay, |es| {
            let reminded = es.iter().any(|e| matches!(e, BackendEvent::RemindersDue(1)));
            let fired = es.iter().any(|e| {
                matches!(e, BackendEvent::AutomationLoaded(data) if data.jobs.iter().any(|j| j.fired))
            });
            reminded && fired
        }).await;
        assert!(fired_after_quiet, "expected deferred reminder to fire after quiet hours ended: {events:?}");
        Ok(())
    }

    #[tokio::test]
    async fn hydrate_cached_media_paths_restores_file_video_and_audio() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let paths = test_paths(tmp.path());
        paths.ensure_dirs()?;
        let media = MediaCacheManager::new(paths.clone())?;
        let store = Arc::new(StdMutex::new(SqliteStore::open_in_memory()?));

        let file_cached = media
            .save_media_file("f_hyd", MediaKind::File, Some("doc.pdf"), b"pdf")
            .await?;
        let video_cached = media
            .save_media_file("v_hyd", MediaKind::Video, None, b"mp4")
            .await?;
        let audio_cached = media
            .save_media_file("a_hyd", MediaKind::Audio, None, b"m4a")
            .await?;

        let msgs = vec![
            ChatMessage {
                id: "f_hyd".into(),
                chat_mid: "c1".into(),
                sender_mid: "u1".into(),
                sender_name: None,
                is_outgoing: false,
                content: MessageContent::File {
                    message_id: "f_hyd".into(),
                    file_name: "doc.pdf".into(),
                    file_size: 3,
                    local_path: None,
                },
                created_at: 1,
                is_e2ee: false,
                reply_to_message_id: None,
                is_unsent: false,
                reactions: vec![],
            },
            ChatMessage {
                id: "v_hyd".into(),
                chat_mid: "c1".into(),
                sender_mid: "u1".into(),
                sender_name: None,
                is_outgoing: false,
                content: MessageContent::Video {
                    message_id: "v_hyd".into(),
                    duration_ms: Some(1000),
                    preview_local_path: None,
                    local_path: None,
                },
                created_at: 2,
                is_e2ee: false,
                reply_to_message_id: None,
                is_unsent: false,
                reactions: vec![],
            },
            ChatMessage {
                id: "a_hyd".into(),
                chat_mid: "c1".into(),
                sender_mid: "u1".into(),
                sender_name: None,
                is_outgoing: false,
                content: MessageContent::Audio {
                    message_id: "a_hyd".into(),
                    duration_ms: Some(500),
                    local_path: None,
                },
                created_at: 3,
                is_e2ee: false,
                reply_to_message_id: None,
                is_unsent: false,
                reactions: vec![],
            },
        ];
        store.lock().unwrap().upsert_messages(&msgs)?;

        let (evt_tx, evt_rx) = std::sync::mpsc::channel();
        let (incoming_tx, _incoming_rx) = mpsc::unbounded_channel();
        let (auth_tx, _auth_rx) = mpsc::unbounded_channel();
        let ctx = WorkerCtx {
            concealed: Arc::new(AtomicBool::new(false)),
            retired: Arc::new(AtomicBool::new(false)),
            authenticating: Arc::new(AtomicBool::new(false)),
            authenticated: auth_tx,
            login_gen: Arc::new(AtomicU64::new(0)),
            qr_login_task: Arc::new(StdMutex::new(None)),
            automation: Default::default(),
            downloads: Default::default(),
            cache_epoch: Arc::new(AtomicU64::new(0)),
            db_path: paths.db_path.clone(),
            session: tokio::sync::watch::channel(()).0,
            backend: Arc::new(MockLineBackend::new(true)),
            store: Arc::clone(&store),
            media,
            sound_player: Arc::new(NotificationSoundPlayer::new(paths.cache_dir.clone())),
            sound_config: Arc::new(StdMutex::new(NotificationSoundConfig::default())),
            desktop_notifier: Arc::new(DesktopNotifier::new()),
            desktop_notify_config: Arc::new(StdMutex::new(DesktopNotificationConfig::default())),
            window_focused: Arc::new(AtomicBool::new(true)),
            my_mid: Arc::new(StdMutex::new(Some("me".into()))),
            active_chat_mid: Arc::new(StdMutex::new(None)),
            chat_mutation_seq: Arc::new(AtomicU64::new(0)),
            local_chat_mutations: Arc::new(StdMutex::new(HashMap::new())),
            avatar_download_sem: Arc::new(Semaphore::new(2)),
            media_download_sem: Arc::new(Semaphore::new(2)),
            refresh_in_flight: Arc::new(AtomicBool::new(false)),
            evt_tx,
            repaint: Arc::new(|| {}),
            incoming_tx,
        };

        ctx.hydrate_cached_media_paths_from_disk(&msgs);

        let mut ready_keys = std::collections::HashMap::new();
        let deadline = Instant::now() + Duration::from_secs(2);
        while ready_keys.len() < 3 && Instant::now() < deadline {
            while let Ok(evt) = evt_rx.try_recv() {
                if let BackendEvent::MediaReady { key, local_path } = evt {
                    ready_keys.insert(key, local_path);
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(ready_keys.get("media:f_hyd"), Some(&file_cached));
        assert_eq!(ready_keys.get("media:v_hyd"), Some(&video_cached));
        assert_eq!(ready_keys.get("media:a_hyd"), Some(&audio_cached));

        let s = store.lock().unwrap();
        match s.get_message_by_id("f_hyd")?.unwrap().content {
            MessageContent::File { local_path, .. } => assert_eq!(local_path, Some(file_cached)),
            other => panic!("unexpected: {other:?}"),
        }
        match s.get_message_by_id("v_hyd")?.unwrap().content {
            MessageContent::Video { local_path, .. } => assert_eq!(local_path, Some(video_cached)),
            other => panic!("unexpected: {other:?}"),
        }
        match s.get_message_by_id("a_hyd")?.unwrap().content {
            MessageContent::Audio { local_path, .. } => assert_eq!(local_path, Some(audio_cached)),
            other => panic!("unexpected: {other:?}"),
        }
        Ok(())
    }

    #[tokio::test]
    async fn clear_media_cache_command_removes_files_and_clears_sqlite_paths() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let paths = test_paths(tmp.path());
        let backend: Arc<dyn LineBackend> = Arc::new(MockLineBackend::new(true));
        let bridge = spawn_backend(
            &tokio::runtime::Handle::current(),
            backend,
            paths.clone(),
            Arc::new(|| {}),
        )?;
        login_for_test(&bridge).await;

        let acct = paths.for_account("u_me_mock");
        std::fs::create_dir_all(&acct.files_dir)?;
        let cached_file = acct.files_dir.join("msg_c_test.pdf");
        std::fs::write(&cached_file, b"cached pdf payload")?;
        {
            let mut store = SqliteStore::open(&acct.db_path)?;
            store.upsert_message(&ChatMessage {
                id: "msg_c".into(),
                chat_mid: "u_mint".into(),
                sender_mid: "u_mint".into(),
                sender_name: None,
                is_outgoing: false,
                content: MessageContent::File {
                    message_id: "msg_c".into(),
                    file_name: "test.pdf".into(),
                    file_size: 18,
                    local_path: Some(cached_file.clone()),
                },
                created_at: now_ms(),
                is_e2ee: false,
                reply_to_message_id: None,
                is_unsent: false,
                reactions: vec![],
            })?;
        }

        bridge.send(UiCommand::ClearMediaCache);
        let mut events = Vec::new();
        assert!(
            wait_for_event(&bridge, &mut events, Duration::from_secs(3), |evts| {
                evts.iter()
                    .any(|e| matches!(e, BackendEvent::MediaCacheCleared { freed_bytes } if *freed_bytes >= 18))
            })
            .await
        );
        assert!(!cached_file.exists());

        let store = SqliteStore::open(&acct.db_path)?;
        match store.get_message_by_id("msg_c")?.unwrap().content {
            MessageContent::File {
                local_path,
                file_name,
                ..
            } => {
                assert_eq!(local_path, None);
                assert_eq!(file_name, "test.pdf");
            }
            other => panic!("unexpected: {other:?}"),
        }
        Ok(())
    }

    struct RawMetaTestBackend {
        inner: MockLineBackend,
        raw_store: tokio::sync::RwLock<std::collections::HashMap<String, String>>,
        payload: Vec<u8>,
    }

    #[async_trait::async_trait]
    impl LineBackend for RawMetaTestBackend {
        async fn restore_session(&self) -> Result<Option<crate::protocol::LoginProfile>> {
            self.inner.restore_session().await
        }
        async fn login_with_qr(
            &self,
            on_qr: Arc<dyn Fn(String) + Send + Sync>,
            on_pin: Arc<dyn Fn(String) + Send + Sync>,
        ) -> Result<crate::protocol::LoginProfile> {
            self.inner.login_with_qr(on_qr, on_pin).await
        }
        async fn fetch_chats(&self) -> Result<Vec<ChatSummary>> {
            self.inner.fetch_chats().await
        }
        async fn fetch_recent_messages(
            &self,
            chat_mid: &str,
            limit: usize,
        ) -> Result<Vec<ChatMessage>> {
            self.inner.fetch_recent_messages(chat_mid, limit).await
        }
        async fn send_text(
            &self,
            chat_mid: &str,
            text: &str,
            reply: Option<&str>,
        ) -> Result<ChatMessage> {
            self.inner.send_text(chat_mid, text, reply).await
        }
        async fn send_image(&self, chat_mid: &str, path: &std::path::Path) -> Result<ChatMessage> {
            self.inner.send_image(chat_mid, path).await
        }
        async fn send_file(&self, chat_mid: &str, path: &std::path::Path) -> Result<ChatMessage> {
            self.inner.send_file(chat_mid, path).await
        }
        async fn send_sticker(
            &self,
            chat_mid: &str,
            pkg: &str,
            sid: &str,
            ver: &str,
            opt: Option<&str>,
        ) -> Result<ChatMessage> {
            self.inner.send_sticker(chat_mid, pkg, sid, ver, opt).await
        }
        async fn download_media(&self, message_id: &str, _preview: bool) -> Result<Vec<u8>> {
            let map = self.raw_store.read().await;
            anyhow::ensure!(
                map.contains_key(message_id),
                "missing E2EE raw metadata for {message_id}"
            );
            Ok(self.payload.clone())
        }
        async fn export_raw_media_meta(&self, message_id: &str) -> Option<String> {
            self.raw_store.read().await.get(message_id).cloned()
        }
        async fn import_raw_media_meta(&self, message_id: &str, raw_json: &str) -> Result<()> {
            self.raw_store
                .write()
                .await
                .entry(message_id.to_string())
                .or_insert_with(|| raw_json.to_string());
            Ok(())
        }
        async fn start_listening(
            &self,
            tx: mpsc::UnboundedSender<ProtocolEvent>,
        ) -> Result<()> {
            self.inner.start_listening(tx).await
        }
        async fn logout(&self) -> Result<()> {
            self.inner.logout().await
        }
    }

    #[tokio::test]
    async fn save_media_to_dest_handles_cached_uncached_and_e2ee_raw_meta_across_restart(
    ) -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let paths = test_paths(tmp.path());
        paths.ensure_dirs()?;
        let media = MediaCacheManager::new(paths.clone())?;
        let store = Arc::new(StdMutex::new(SqliteStore::open_in_memory()?));
        store.lock().unwrap().upsert_message(&ChatMessage {
            id: "e2ee_file".into(),
            chat_mid: "c1".into(),
            sender_mid: "u1".into(),
            sender_name: None,
            is_outgoing: false,
            content: MessageContent::File {
                message_id: "e2ee_file".into(),
                file_name: "secret.pdf".into(),
                file_size: 16,
                local_path: None,
            },
            created_at: 100,
            is_e2ee: true,
            reply_to_message_id: None,
            is_unsent: false,
            reactions: vec![],
        })?;

        let raw_json = r#"{"t":"struct","v":{"chunks":{"t":"list","v":[{"t":"bin","v":"deadbeef"}]}}}"#;
        let expected_bytes = b"decrypted-secret".to_vec();

        // Simulate exporting raw metadata from a previous session into SQLite.
        let old_backend = Arc::new(RawMetaTestBackend {
            inner: MockLineBackend::new(true),
            raw_store: tokio::sync::RwLock::new(std::collections::HashMap::from([(
                "e2ee_file".to_string(),
                raw_json.to_string(),
            )])),
            payload: expected_bytes.clone(),
        });
        let exported = old_backend
            .export_raw_media_meta("e2ee_file")
            .await
            .expect("exported raw meta");
        store
            .lock()
            .unwrap()
            .upsert_raw_media_meta("e2ee_file", &exported)?;

        // Simulate restart with a brand new backend that has an EMPTY in-memory raw_store.
        let new_backend = Arc::new(RawMetaTestBackend {
            inner: MockLineBackend::new(true),
            raw_store: tokio::sync::RwLock::new(std::collections::HashMap::new()),
            payload: expected_bytes.clone(),
        });
        let (evt_tx, evt_rx) = std::sync::mpsc::channel();
        let (incoming_tx, _incoming_rx) = mpsc::unbounded_channel();
        let (auth_tx, _auth_rx) = mpsc::unbounded_channel();
        let session_tx = tokio::sync::watch::channel(()).0;
        let session_rx = session_tx.subscribe();
        let ctx = WorkerCtx {
            concealed: Arc::new(AtomicBool::new(false)),
            retired: Arc::new(AtomicBool::new(false)),
            authenticating: Arc::new(AtomicBool::new(false)),
            authenticated: auth_tx,
            login_gen: Arc::new(AtomicU64::new(0)),
            qr_login_task: Arc::new(StdMutex::new(None)),
            automation: Default::default(),
            downloads: Default::default(),
            cache_epoch: Arc::new(AtomicU64::new(0)),
            db_path: paths.db_path.clone(),
            session: session_tx,
            backend: new_backend,
            store: Arc::clone(&store),
            media: media.clone(),
            sound_player: Arc::new(NotificationSoundPlayer::new(paths.cache_dir.clone())),
            sound_config: Arc::new(StdMutex::new(NotificationSoundConfig::default())),
            desktop_notifier: Arc::new(DesktopNotifier::new()),
            desktop_notify_config: Arc::new(StdMutex::new(DesktopNotificationConfig::default())),
            window_focused: Arc::new(AtomicBool::new(true)),
            my_mid: Arc::new(StdMutex::new(Some("me".into()))),
            active_chat_mid: Arc::new(StdMutex::new(None)),
            chat_mutation_seq: Arc::new(AtomicU64::new(0)),
            local_chat_mutations: Arc::new(StdMutex::new(HashMap::new())),
            avatar_download_sem: Arc::new(Semaphore::new(2)),
            media_download_sem: Arc::new(Semaphore::new(2)),
            refresh_in_flight: Arc::new(AtomicBool::new(false)),
            evt_tx,
            repaint: Arc::new(|| {}),
            incoming_tx,
        };

        // 1. Uncached E2EE file: hydrates raw meta from SQLite, downloads, caches, saves atomically.
        let dest1 = tmp.path().join("saved_1.pdf");
        let att = crate::domain::Attachment {
            id: "e2ee_file".into(),
            kind: MediaKind::File,
            filename: Some("secret.pdf".into()),
        };
        ctx.save_media_to_dest(att.clone(), None, dest1.clone(), &session_rx)
            .await;
        assert_eq!(std::fs::read(&dest1)?, expected_bytes);
        let events: Vec<_> = evt_rx.try_iter().collect();
        assert!(events
            .iter()
            .any(|e| matches!(e, BackendEvent::InfoToast(msg) if msg.contains("บันทึกไฟล์สำเร็จ"))));
        let cached_after = match store.lock().unwrap().get_message_by_id("e2ee_file")?.unwrap().content {
            MessageContent::File { local_path, .. } => local_path.expect("cached path saved in DB"),
            other => panic!("unexpected: {other:?}"),
        };
        assert!(cached_after.is_file());

        // 2. Cached file: copies directly without re-downloading.
        let dest2 = tmp.path().join("saved_2.pdf");
        ctx.save_media_to_dest(att, Some(cached_after), dest2.clone(), &session_rx)
            .await;
        assert_eq!(std::fs::read(&dest2)?, expected_bytes);
        let events2: Vec<_> = evt_rx.try_iter().collect();
        assert!(events2
            .iter()
            .any(|e| matches!(e, BackendEvent::InfoToast(msg) if msg.contains("บันทึกไฟล์สำเร็จ"))));
        Ok(())
    }

    #[tokio::test]
    async fn e2ee_media_download_without_raw_meta_fails_without_plaintext_fallback() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let paths = test_paths(tmp.path());
        paths.ensure_dirs()?;
        let media = MediaCacheManager::new(paths.clone())?;
        let store = Arc::new(StdMutex::new(SqliteStore::open_in_memory()?));
        store.lock().unwrap().upsert_message(&ChatMessage {
            id: "e2ee_missing_key".into(),
            chat_mid: "c1".into(),
            sender_mid: "u1".into(),
            sender_name: None,
            is_outgoing: false,
            content: MessageContent::File {
                message_id: "e2ee_missing_key".into(),
                file_name: "secret.pdf".into(),
                file_size: 16,
                local_path: None,
            },
            created_at: 100,
            is_e2ee: true,
            reply_to_message_id: None,
            is_unsent: false,
            reactions: vec![],
        })?;

        struct PlaintextFallbackTrapBackend {
            inner: MockLineBackend,
            download_calls: AtomicUsize,
        }

        #[async_trait::async_trait]
        impl LineBackend for PlaintextFallbackTrapBackend {
            async fn restore_session(&self) -> Result<Option<crate::protocol::LoginProfile>> {
                self.inner.restore_session().await
            }
            async fn login_with_qr(
                &self,
                on_qr: Arc<dyn Fn(String) + Send + Sync>,
                on_pin: Arc<dyn Fn(String) + Send + Sync>,
            ) -> Result<crate::protocol::LoginProfile> {
                self.inner.login_with_qr(on_qr, on_pin).await
            }
            async fn fetch_chats(&self) -> Result<Vec<ChatSummary>> {
                self.inner.fetch_chats().await
            }
            async fn fetch_recent_messages(
                &self,
                chat_mid: &str,
                limit: usize,
            ) -> Result<Vec<ChatMessage>> {
                self.inner.fetch_recent_messages(chat_mid, limit).await
            }
            async fn send_text(
                &self,
                chat_mid: &str,
                text: &str,
                reply: Option<&str>,
            ) -> Result<ChatMessage> {
                self.inner.send_text(chat_mid, text, reply).await
            }
            async fn send_image(&self, chat_mid: &str, p: &std::path::Path) -> Result<ChatMessage> {
                self.inner.send_image(chat_mid, p).await
            }
            async fn send_file(&self, chat_mid: &str, p: &std::path::Path) -> Result<ChatMessage> {
                self.inner.send_file(chat_mid, p).await
            }
            async fn send_sticker(
                &self,
                chat_mid: &str,
                pkg: &str,
                sid: &str,
                ver: &str,
                opt: Option<&str>,
            ) -> Result<ChatMessage> {
                self.inner.send_sticker(chat_mid, pkg, sid, ver, opt).await
            }
            async fn download_media(&self, _message_id: &str, _preview: bool) -> Result<Vec<u8>> {
                self.download_calls.fetch_add(1, Ordering::AcqRel);
                Ok(b"raw-ciphertext-should-never-be-saved".to_vec())
            }
            async fn start_listening(
                &self,
                tx: mpsc::UnboundedSender<ProtocolEvent>,
            ) -> Result<()> {
                self.inner.start_listening(tx).await
            }
            async fn logout(&self) -> Result<()> {
                self.inner.logout().await
            }
        }

        let trap = Arc::new(PlaintextFallbackTrapBackend {
            inner: MockLineBackend::new(true),
            download_calls: AtomicUsize::new(0),
        });
        let (evt_tx, evt_rx) = std::sync::mpsc::channel();
        let (incoming_tx, _incoming_rx) = mpsc::unbounded_channel();
        let (auth_tx, _auth_rx) = mpsc::unbounded_channel();
        let session_tx = tokio::sync::watch::channel(()).0;
        let session_rx = session_tx.subscribe();
        let ctx = WorkerCtx {
            concealed: Arc::new(AtomicBool::new(false)),
            retired: Arc::new(AtomicBool::new(false)),
            authenticating: Arc::new(AtomicBool::new(false)),
            authenticated: auth_tx,
            login_gen: Arc::new(AtomicU64::new(0)),
            qr_login_task: Arc::new(StdMutex::new(None)),
            automation: Default::default(),
            downloads: Default::default(),
            cache_epoch: Arc::new(AtomicU64::new(0)),
            db_path: paths.db_path.clone(),
            session: session_tx,
            backend: trap.clone(),
            store,
            media,
            sound_player: Arc::new(NotificationSoundPlayer::new(paths.cache_dir.clone())),
            sound_config: Arc::new(StdMutex::new(NotificationSoundConfig::default())),
            desktop_notifier: Arc::new(DesktopNotifier::new()),
            desktop_notify_config: Arc::new(StdMutex::new(DesktopNotificationConfig::default())),
            window_focused: Arc::new(AtomicBool::new(true)),
            my_mid: Arc::new(StdMutex::new(Some("me".into()))),
            active_chat_mid: Arc::new(StdMutex::new(None)),
            chat_mutation_seq: Arc::new(AtomicU64::new(0)),
            local_chat_mutations: Arc::new(StdMutex::new(HashMap::new())),
            avatar_download_sem: Arc::new(Semaphore::new(2)),
            media_download_sem: Arc::new(Semaphore::new(2)),
            refresh_in_flight: Arc::new(AtomicBool::new(false)),
            evt_tx,
            repaint: Arc::new(|| {}),
            incoming_tx,
        };

        let dest = tmp.path().join("should_not_exist.pdf");
        let att = crate::domain::Attachment {
            id: "e2ee_missing_key".into(),
            kind: MediaKind::File,
            filename: Some("secret.pdf".into()),
        };
        ctx.save_media_to_dest(att, None, dest.clone(), &session_rx)
            .await;

        assert_eq!(
            trap.download_calls.load(Ordering::Acquire),
            0,
            "must NOT fall back to plaintext OBS download when E2EE raw metadata is missing"
        );
        assert!(!dest.exists(), "ciphertext must never be written to disk");
        let events: Vec<_> = evt_rx.try_iter().collect();
        assert!(
            events.iter().any(|e| matches!(
                e,
                BackendEvent::DownloadChanged {
                    state: crate::domain::DownloadState::Failed(msg),
                    ..
                } if msg.contains("E2EE")
            )),
            "expected DownloadState::Failed mentioning E2EE, got {events:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn logout_cancels_in_flight_backend_tasks_via_session_watch() -> Result<()> {
        struct SlowTaskBackend {
            inner: MockLineBackend,
            react_started: Arc<tokio::sync::Notify>,
            react_dropped: Arc<tokio::sync::Notify>,
        }

        struct DropNotify(Arc<tokio::sync::Notify>);
        impl Drop for DropNotify {
            fn drop(&mut self) {
                self.0.notify_one();
            }
        }

        #[async_trait::async_trait]
        impl LineBackend for SlowTaskBackend {
            async fn restore_session(&self) -> Result<Option<crate::protocol::LoginProfile>> {
                self.inner.restore_session().await
            }
            async fn login_with_qr(
                &self,
                on_qr: Arc<dyn Fn(String) + Send + Sync>,
                on_pin: Arc<dyn Fn(String) + Send + Sync>,
            ) -> Result<crate::protocol::LoginProfile> {
                self.inner.login_with_qr(on_qr, on_pin).await
            }
            async fn fetch_chats(&self) -> Result<Vec<ChatSummary>> {
                self.inner.fetch_chats().await
            }
            async fn fetch_recent_messages(
                &self,
                chat_mid: &str,
                limit: usize,
            ) -> Result<Vec<ChatMessage>> {
                self.inner.fetch_recent_messages(chat_mid, limit).await
            }
            async fn send_text(
                &self,
                chat_mid: &str,
                text: &str,
                reply: Option<&str>,
            ) -> Result<ChatMessage> {
                self.inner.send_text(chat_mid, text, reply).await
            }
            async fn send_image(&self, chat_mid: &str, p: &std::path::Path) -> Result<ChatMessage> {
                self.inner.send_image(chat_mid, p).await
            }
            async fn send_file(&self, chat_mid: &str, p: &std::path::Path) -> Result<ChatMessage> {
                self.inner.send_file(chat_mid, p).await
            }
            async fn send_sticker(
                &self,
                chat_mid: &str,
                pkg: &str,
                sid: &str,
                ver: &str,
                opt: Option<&str>,
            ) -> Result<ChatMessage> {
                self.inner.send_sticker(chat_mid, pkg, sid, ver, opt).await
            }
            async fn download_media(&self, message_id: &str, preview: bool) -> Result<Vec<u8>> {
                self.inner.download_media(message_id, preview).await
            }
            async fn react_message(
                &self,
                _chat_mid: &str,
                _message_id: &str,
                _reaction: Option<crate::domain::ReactionKind>,
            ) -> Result<()> {
                let _guard = DropNotify(Arc::clone(&self.react_dropped));
                self.react_started.notify_one();
                std::future::pending::<()>().await;
                Ok(())
            }
            async fn start_listening(
                &self,
                tx: mpsc::UnboundedSender<ProtocolEvent>,
            ) -> Result<()> {
                self.inner.start_listening(tx).await
            }
            async fn logout(&self) -> Result<()> {
                self.inner.logout().await
            }
        }

        let tmp = tempfile::tempdir()?;
        let paths = test_paths(tmp.path());
        let react_started = Arc::new(tokio::sync::Notify::new());
        let react_dropped = Arc::new(tokio::sync::Notify::new());
        let backend: Arc<dyn LineBackend> = Arc::new(SlowTaskBackend {
            inner: MockLineBackend::new(true),
            react_started: Arc::clone(&react_started),
            react_dropped: Arc::clone(&react_dropped),
        });
        let bridge = spawn_backend(
            &tokio::runtime::Handle::current(),
            backend,
            paths,
            Arc::new(|| {}),
        )?;
        login_for_test(&bridge).await;

        bridge.send(UiCommand::ReactMessage {
            chat_mid: "u_mint".into(),
            message_id: "mock_mint_1".into(),
            reaction: Some(crate::domain::ReactionKind::Love),
        });
        tokio::time::timeout(Duration::from_secs(2), react_started.notified())
            .await
            .expect("react_message task should start");

        bridge.send(UiCommand::Logout);
        tokio::time::timeout(Duration::from_secs(2), react_dropped.notified())
            .await
            .expect("Logout must cancel in-flight react_message task via session.changed()");

        Ok(())
    }

    #[tokio::test]
    async fn concealed_blocks_mark_read_and_unread_clear_on_incoming_and_focus() -> Result<()> {
        struct ReadSpyBackend {
            inner: MockLineBackend,
            mark_read_calls: Arc<StdMutex<Vec<(String, String)>>>,
        }

        #[async_trait::async_trait]
        impl LineBackend for ReadSpyBackend {
            fn requires_raw_media_meta_for_e2ee(&self) -> bool {
                false
            }
            async fn restore_session(&self) -> Result<Option<crate::protocol::LoginProfile>> {
                self.inner.restore_session().await
            }
            async fn login_with_qr(
                &self,
                on_qr: Arc<dyn Fn(String) + Send + Sync>,
                on_pin: Arc<dyn Fn(String) + Send + Sync>,
            ) -> Result<crate::protocol::LoginProfile> {
                self.inner.login_with_qr(on_qr, on_pin).await
            }
            async fn fetch_chats(&self) -> Result<Vec<ChatSummary>> {
                self.inner.fetch_chats().await
            }
            async fn fetch_recent_messages(
                &self,
                chat_mid: &str,
                limit: usize,
            ) -> Result<Vec<ChatMessage>> {
                self.inner.fetch_recent_messages(chat_mid, limit).await
            }
            async fn send_text(
                &self,
                chat_mid: &str,
                text: &str,
                reply_to: Option<&str>,
            ) -> Result<ChatMessage> {
                self.inner.send_text(chat_mid, text, reply_to).await
            }
            async fn send_image(
                &self,
                chat_mid: &str,
                p: &std::path::Path,
            ) -> Result<ChatMessage> {
                self.inner.send_image(chat_mid, p).await
            }
            async fn send_file(
                &self,
                chat_mid: &str,
                p: &std::path::Path,
            ) -> Result<ChatMessage> {
                self.inner.send_file(chat_mid, p).await
            }
            async fn send_sticker(
                &self,
                chat_mid: &str,
                pkg: &str,
                id: &str,
                ver: &str,
                opt: Option<&str>,
            ) -> Result<ChatMessage> {
                self.inner.send_sticker(chat_mid, pkg, id, ver, opt).await
            }
            async fn download_media(&self, id: &str, preview: bool) -> Result<Vec<u8>> {
                self.inner.download_media(id, preview).await
            }
            async fn mark_chat_read(&self, chat_mid: &str, last_message_id: &str) -> Result<()> {
                self.mark_read_calls
                    .lock()
                    .unwrap()
                    .push((chat_mid.to_string(), last_message_id.to_string()));
                Ok(())
            }
            async fn start_listening(
                &self,
                tx: mpsc::UnboundedSender<ProtocolEvent>,
            ) -> Result<()> {
                self.inner.start_listening(tx).await
            }
            async fn logout(&self) -> Result<()> {
                self.inner.logout().await
            }
        }

        let tmp = tempfile::tempdir()?;
        let paths = test_paths(tmp.path());
        let mark_read_calls = Arc::new(StdMutex::new(Vec::new()));
        let spy = Arc::new(ReadSpyBackend {
            inner: MockLineBackend::new(true),
            mark_read_calls: Arc::clone(&mark_read_calls),
        });
        let bridge = spawn_backend(
            &tokio::runtime::Handle::current(),
            spy.clone(),
            paths,
            Arc::new(|| {}),
        )?;
        login_for_test(&bridge).await;

        bridge.send(UiCommand::SelectChat {
            chat_mid: "u_mint".into(),
        });
        let mut events = Vec::new();
        assert!(
            wait_for_event(&bridge, &mut events, Duration::from_secs(3), |es| {
                es.iter().any(|e| {
                    matches!(e, BackendEvent::MessagesLoaded { chat_mid, .. } if chat_mid == "u_mint")
                })
            })
            .await
        );
        let (tx, rx) = std::sync::mpsc::channel();
        bridge.send(UiCommand::Flush(tx));
        let _ = tokio::task::spawn_blocking(move || rx.recv_timeout(Duration::from_secs(2))).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        mark_read_calls.lock().unwrap().clear();

        // Engage privacy lock (`concealed = true`) while window is focused on u_mint.
        bridge.concealed.store(true, Ordering::Release);
        events.clear();
        spy.inner.emit_protocol_event(ProtocolEvent::Message(ChatMessage {
            id: "concealed_msg_1".into(),
            chat_mid: "u_mint".into(),
            sender_mid: "u_mint".into(),
            sender_name: Some("Mint".into()),
            is_outgoing: false,
            content: MessageContent::Text("secret while locked".into()),
            created_at: now_ms(),
            is_e2ee: true,
            reply_to_message_id: None,
            is_unsent: false,
            reactions: vec![],
        }));

        // Unread count must increment because app is concealed, and mark_chat_read must NOT fire.
        assert!(
            wait_for_event(&bridge, &mut events, Duration::from_secs(3), |es| {
                es.iter().any(|e| {
                    matches!(e, BackendEvent::ChatsLoaded(chats)
                        if chats.iter().any(|c| c.chat_mid == "u_mint" && c.unread_count == 1))
                })
            })
            .await
        );
        let (tx, rx) = std::sync::mpsc::channel();
        bridge.send(UiCommand::Flush(tx));
        let _ = tokio::task::spawn_blocking(move || rx.recv_timeout(Duration::from_secs(2))).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            mark_read_calls.lock().unwrap().is_empty(),
            "mark_chat_read must not fire while concealed"
        );

        // WindowFocusChanged(true) while still concealed must NOT clear unread or send read receipt.
        events.clear();
        bridge.send(UiCommand::WindowFocusChanged(true));
        let (tx, rx) = std::sync::mpsc::channel();
        bridge.send(UiCommand::Flush(tx));
        let _ = tokio::task::spawn_blocking(move || rx.recv_timeout(Duration::from_secs(2))).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            mark_read_calls.lock().unwrap().is_empty(),
            "WindowFocusChanged(true) while concealed must not send mark_chat_read"
        );

        // Unlocking (`concealed = false`) + WindowFocusChanged(true) now clears unread and marks read.
        bridge.concealed.store(false, Ordering::Release);
        bridge.send(UiCommand::WindowFocusChanged(true));
        assert!(
            wait_for_event(&bridge, &mut events, Duration::from_secs(3), |es| {
                es.iter().any(|e| {
                    matches!(e, BackendEvent::ChatsLoaded(chats)
                        if chats.iter().any(|c| c.chat_mid == "u_mint" && c.unread_count == 0))
                })
            })
            .await
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            mark_read_calls
                .lock()
                .unwrap()
                .iter()
                .any(|(mid, id)| mid == "u_mint" && id == "concealed_msg_1"),
            "expected mark_chat_read after unlocking"
        );

        Ok(())
    }

    #[tokio::test]
    async fn select_chat_fetch_error_does_not_send_mark_chat_read() -> Result<()> {
        struct FailFetchBackend {
            inner: MockLineBackend,
            mark_read_calls: Arc<StdMutex<Vec<(String, String)>>>,
        }

        #[async_trait::async_trait]
        impl LineBackend for FailFetchBackend {
            fn requires_raw_media_meta_for_e2ee(&self) -> bool {
                false
            }
            async fn restore_session(&self) -> Result<Option<crate::protocol::LoginProfile>> {
                self.inner.restore_session().await
            }
            async fn login_with_qr(
                &self,
                on_qr: Arc<dyn Fn(String) + Send + Sync>,
                on_pin: Arc<dyn Fn(String) + Send + Sync>,
            ) -> Result<crate::protocol::LoginProfile> {
                self.inner.login_with_qr(on_qr, on_pin).await
            }
            async fn fetch_chats(&self) -> Result<Vec<ChatSummary>> {
                self.inner.fetch_chats().await
            }
            async fn fetch_recent_messages(
                &self,
                _chat_mid: &str,
                _limit: usize,
            ) -> Result<Vec<ChatMessage>> {
                anyhow::bail!("simulated RPC outage")
            }
            async fn send_text(
                &self,
                chat_mid: &str,
                text: &str,
                reply_to: Option<&str>,
            ) -> Result<ChatMessage> {
                self.inner.send_text(chat_mid, text, reply_to).await
            }
            async fn send_image(
                &self,
                chat_mid: &str,
                p: &std::path::Path,
            ) -> Result<ChatMessage> {
                self.inner.send_image(chat_mid, p).await
            }
            async fn send_file(
                &self,
                chat_mid: &str,
                p: &std::path::Path,
            ) -> Result<ChatMessage> {
                self.inner.send_file(chat_mid, p).await
            }
            async fn send_sticker(
                &self,
                chat_mid: &str,
                pkg: &str,
                id: &str,
                ver: &str,
                opt: Option<&str>,
            ) -> Result<ChatMessage> {
                self.inner.send_sticker(chat_mid, pkg, id, ver, opt).await
            }
            async fn download_media(&self, id: &str, preview: bool) -> Result<Vec<u8>> {
                self.inner.download_media(id, preview).await
            }
            async fn mark_chat_read(&self, chat_mid: &str, last_message_id: &str) -> Result<()> {
                self.mark_read_calls
                    .lock()
                    .unwrap()
                    .push((chat_mid.to_string(), last_message_id.to_string()));
                Ok(())
            }
            async fn start_listening(
                &self,
                tx: mpsc::UnboundedSender<ProtocolEvent>,
            ) -> Result<()> {
                self.inner.start_listening(tx).await
            }
            async fn logout(&self) -> Result<()> {
                self.inner.logout().await
            }
        }

        let tmp = tempfile::tempdir()?;
        let paths = test_paths(tmp.path());
        let mark_read_calls = Arc::new(StdMutex::new(Vec::new()));
        let backend: Arc<dyn LineBackend> = Arc::new(FailFetchBackend {
            inner: MockLineBackend::new(true),
            mark_read_calls: Arc::clone(&mark_read_calls),
        });
        let bridge = spawn_backend(
            &tokio::runtime::Handle::current(),
            backend,
            paths.clone(),
            Arc::new(|| {}),
        )?;
        login_for_test(&bridge).await;

        // Pre-seed a cached message in SQLite so cached_newest_id is Some(...) even though fetch fails.
        {
            let mut store = SqliteStore::open(&paths.for_account("u_me_mock").db_path)?;
            store.upsert_message(&ChatMessage {
                id: "cached_old_1".into(),
                chat_mid: "u_mint".into(),
                sender_mid: "u_mint".into(),
                sender_name: None,
                is_outgoing: false,
                content: MessageContent::Text("cached".into()),
                created_at: 100,
                is_e2ee: false,
                reply_to_message_id: None,
                is_unsent: false,
                reactions: vec![],
            })?;
        }

        let mut events = Vec::new();
        bridge.send(UiCommand::SelectChat {
            chat_mid: "u_mint".into(),
        });
        assert!(
            wait_for_event(&bridge, &mut events, Duration::from_secs(3), |es| {
                es.iter().any(|e| {
                    matches!(e, BackendEvent::ErrorToast(msg) if msg.contains("simulated RPC outage"))
                })
            })
            .await
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            mark_read_calls.lock().unwrap().is_empty(),
            "mark_chat_read must not be called when fetch_recent_messages fails"
        );
        Ok(())
    }

    #[tokio::test]
    async fn start_qr_login_while_authenticating_cancels_previous_and_starts_fresh() -> Result<()> {
        struct MultiAttemptQrBackend {
            inner: MockLineBackend,
            attempts: Arc<AtomicUsize>,
            first_dropped: Arc<tokio::sync::Notify>,
            first_started: Arc<tokio::sync::Notify>,
        }

        struct DropNotify(Arc<tokio::sync::Notify>);
        impl Drop for DropNotify {
            fn drop(&mut self) {
                self.0.notify_one();
            }
        }

        #[async_trait::async_trait]
        impl LineBackend for MultiAttemptQrBackend {
            fn requires_raw_media_meta_for_e2ee(&self) -> bool {
                false
            }
            async fn restore_session(&self) -> Result<Option<crate::protocol::LoginProfile>> {
                Ok(None)
            }
            async fn login_with_qr(
                &self,
                on_qr: Arc<dyn Fn(String) + Send + Sync>,
                on_pin: Arc<dyn Fn(String) + Send + Sync>,
            ) -> Result<crate::protocol::LoginProfile> {
                let attempt = self.attempts.fetch_add(1, Ordering::SeqCst) + 1;
                if attempt == 1 {
                    let _drop_guard = DropNotify(Arc::clone(&self.first_dropped));
                    on_qr("https://line.me/R/au/q/ATTEMPT-1".to_string());
                    self.first_started.notify_one();
                    std::future::pending::<()>().await;
                    unreachable!()
                } else {
                    on_qr("https://line.me/R/au/q/ATTEMPT-2".to_string());
                    self.inner.login_with_qr(on_qr, on_pin).await
                }
            }
            async fn fetch_chats(&self) -> Result<Vec<ChatSummary>> {
                self.inner.fetch_chats().await
            }
            async fn fetch_recent_messages(
                &self,
                chat_mid: &str,
                limit: usize,
            ) -> Result<Vec<ChatMessage>> {
                self.inner.fetch_recent_messages(chat_mid, limit).await
            }
            async fn send_text(
                &self,
                chat_mid: &str,
                text: &str,
                reply_to: Option<&str>,
            ) -> Result<ChatMessage> {
                self.inner.send_text(chat_mid, text, reply_to).await
            }
            async fn send_image(
                &self,
                chat_mid: &str,
                p: &std::path::Path,
            ) -> Result<ChatMessage> {
                self.inner.send_image(chat_mid, p).await
            }
            async fn send_file(
                &self,
                chat_mid: &str,
                p: &std::path::Path,
            ) -> Result<ChatMessage> {
                self.inner.send_file(chat_mid, p).await
            }
            async fn send_sticker(
                &self,
                chat_mid: &str,
                pkg: &str,
                id: &str,
                ver: &str,
                opt: Option<&str>,
            ) -> Result<ChatMessage> {
                self.inner.send_sticker(chat_mid, pkg, id, ver, opt).await
            }
            async fn download_media(&self, id: &str, preview: bool) -> Result<Vec<u8>> {
                self.inner.download_media(id, preview).await
            }
            async fn start_listening(
                &self,
                tx: mpsc::UnboundedSender<ProtocolEvent>,
            ) -> Result<()> {
                self.inner.start_listening(tx).await
            }
            async fn logout(&self) -> Result<()> {
                self.inner.logout().await
            }
        }

        let tmp = tempfile::tempdir()?;
        let paths = test_paths(tmp.path());
        let attempts = Arc::new(AtomicUsize::new(0));
        let first_started = Arc::new(tokio::sync::Notify::new());
        let first_dropped = Arc::new(tokio::sync::Notify::new());
        let backend: Arc<dyn LineBackend> = Arc::new(MultiAttemptQrBackend {
            inner: MockLineBackend::new(true),
            attempts: Arc::clone(&attempts),
            first_dropped: Arc::clone(&first_dropped),
            first_started: Arc::clone(&first_started),
        });
        let bridge = spawn_backend(
            &tokio::runtime::Handle::current(),
            backend,
            paths,
            Arc::new(|| {}),
        )?;

        // Attempt 1 hangs waiting for scan.
        bridge.send(UiCommand::StartQrLogin);
        tokio::time::timeout(Duration::from_secs(2), first_started.notified())
            .await
            .expect("first QR attempt should start");

        // Trigger StartQrLogin again while authenticating -> must abort Attempt 1 and complete Attempt 2!
        let mut events = Vec::new();
        bridge.send(UiCommand::StartQrLogin);
        tokio::time::timeout(Duration::from_secs(2), first_dropped.notified())
            .await
            .expect("second StartQrLogin must abort previous in-flight QR task");

        let logged_in = wait_for_event(&bridge, &mut events, Duration::from_secs(3), |es| {
            let saw_attempt_2 = es.iter().any(|e| {
                matches!(e, BackendEvent::QrChallengeUpdated { url, .. } if url.contains("ATTEMPT-2"))
            });
            let logged = es
                .iter()
                .any(|e| matches!(e, BackendEvent::AuthStateChanged(AuthState::LoggedIn { .. })));
            saw_attempt_2 && logged
        })
        .await;
        assert!(logged_in, "expected second QR login attempt to succeed: {events:?}");
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        Ok(())
    }

    #[tokio::test]
    async fn incoming_echo_does_not_resurrect_unsent_message() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let paths = test_paths(tmp.path());
        let mock = Arc::new(MockLineBackend::new(true));
        let bridge = spawn_backend(
            &tokio::runtime::Handle::current(),
            mock.clone(),
            paths.clone(),
            Arc::new(|| {}),
        )?;
        login_for_test(&bridge).await;

        {
            let mut store = SqliteStore::open(&paths.for_account("u_me_mock").db_path)?;
            store.upsert_message(&ChatMessage {
                id: "unsent_m1".into(),
                chat_mid: "u_mint".into(),
                sender_mid: "u_mint".into(),
                sender_name: Some("Mint".into()),
                is_outgoing: false,
                content: MessageContent::Text("secret".into()),
                created_at: 500,
                is_e2ee: false,
                reply_to_message_id: None,
                is_unsent: false,
                reactions: vec![],
            })?;
            store.mark_message_unsent("unsent_m1")?;
        }

        let mut events = Vec::new();
        mock.emit_protocol_event(ProtocolEvent::Message(ChatMessage {
            id: "unsent_m1".into(),
            chat_mid: "u_mint".into(),
            sender_mid: "u_mint".into(),
            sender_name: Some("Mint".into()),
            is_outgoing: false,
            content: MessageContent::Text("secret resurrected".into()),
            created_at: 500,
            is_e2ee: false,
            reply_to_message_id: None,
            is_unsent: false,
            reactions: vec![],
        }));

        assert!(
            wait_for_event(&bridge, &mut events, Duration::from_secs(3), |es| {
                es.iter().any(|e| {
                    matches!(e, BackendEvent::MessageReceived(m) if m.id == "unsent_m1" && m.is_unsent)
                })
            })
            .await,
            "expected unsent message to remain unsent in UI event: {events:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn deferred_reminder_during_quiet_hours_fires_once_quiet_ends() -> Result<()> {
        use crate::domain::automation::{Change, QuietHours};
        let tmp = tempfile::tempdir()?;
        let paths = test_paths(tmp.path());
        let mock = Arc::new(MockLineBackend::new(true));
        let bridge = spawn_backend(
            &tokio::runtime::Handle::current(),
            mock.clone(),
            paths.clone(),
            Arc::new(|| {}),
        )?;
        login_for_test(&bridge).await;

        {
            let mut store = SqliteStore::open(&paths.for_account("u_me_mock").db_path)?;
            store.upsert_message(&ChatMessage {
                id: "rem_target".into(),
                chat_mid: "u_mint".into(),
                sender_mid: "u_mint".into(),
                sender_name: Some("Mint".into()),
                is_outgoing: false,
                content: MessageContent::Text("remind me".into()),
                created_at: now_ms(),
                is_e2ee: false,
                reply_to_message_id: None,
                is_unsent: false,
                reactions: vec![],
            })?;
        }

        let mut events = Vec::new();
        bridge.send(UiCommand::Automation(Change::Quiet(QuietHours {
            now: true,
            period: None,
        })));
        assert!(
            wait_for_event(&bridge, &mut events, Duration::from_secs(3), |es| {
                es.iter().any(|e| {
                    matches!(e, BackendEvent::AutomationLoaded(s) if s.prefs.quiet.active())
                })
            })
            .await
        );

        events.clear();
        bridge.send(UiCommand::Automation(Change::Remind {
            chat_mid: "u_mint".into(),
            message_id: "rem_target".into(),
            due: now_ms() + 150,
        }));
        assert!(
            wait_for_event(&bridge, &mut events, Duration::from_secs(3), |es| {
                es.iter().any(|e| {
                    matches!(e, BackendEvent::AutomationLoaded(s) if s.jobs.len() == 1 && !s.jobs[0].fired)
                })
            })
            .await
        );

        // Wait past the due time while quiet hours are still active -> reminder must NOT be fired or lost.
        tokio::time::sleep(Duration::from_millis(1200)).await;
        events.extend(bridge.drain_events());
        assert!(!events
            .iter()
            .any(|e| matches!(e, BackendEvent::RemindersDue(_))));

        // Turning off quiet hours must immediately fire the deferred reminder.
        events.clear();
        bridge.send(UiCommand::Automation(Change::Quiet(QuietHours {
            now: false,
            period: None,
        })));
        assert!(
            wait_for_event(&bridge, &mut events, Duration::from_secs(3), |es| {
                es.iter().any(|e| matches!(e, BackendEvent::RemindersDue(1)))
                    && es.iter().any(|e| {
                        matches!(e, BackendEvent::AutomationLoaded(s) if s.jobs.iter().any(|j| j.fired))
                    })
            })
            .await,
            "deferred reminder should fire when quiet hours end: {events:?}"
        );
        Ok(())
    }
}
