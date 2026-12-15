use std::sync::{Arc, Mutex as StdMutex};

use anyhow::{Context, Result};
use tokio::sync::mpsc;
use tracing::warn;

use crate::config::AppPaths;
use crate::domain::{
    AuthState, BackendEvent, ChatMessage, ChatSummary, MediaKind, MessageContent, UiCommand,
};
use crate::media::MediaCacheManager;
use crate::protocol::LineBackend;
use crate::storage::SqliteStore;

const OPEN_TABS_META_KEY: &str = "open_tabs_v1";

/// Thread-safe handle held by the `egui` UI thread to dispatch commands to the Tokio backend
/// and drain resulting events on repaint.
pub struct BridgeHandle {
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
    backend: Arc<dyn LineBackend>,
    store: Arc<StdMutex<SqliteStore>>,
    media: MediaCacheManager,
    evt_tx: std::sync::mpsc::Sender<BackendEvent>,
    repaint: Arc<dyn Fn() + Send + Sync>,
    incoming_tx: mpsc::UnboundedSender<ChatMessage>,
}

impl WorkerCtx {
    fn emit(&self, event: BackendEvent) {
        if self.evt_tx.send(event).is_ok() {
            (self.repaint)();
        }
    }

    async fn with_store<F, T>(&self, f: F) -> Result<T>
    where
        F: FnOnce(&mut SqliteStore) -> Result<T> + Send + 'static,
        T: Send + 'static,
    {
        let store = Arc::clone(&self.store);
        tokio::task::spawn_blocking(move || {
            let mut guard = match store.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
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
        tokio::spawn(async move {
            match worker.backend.fetch_owned_sticker_packs().await {
                Ok(packs) => {
                    worker.emit(BackendEvent::StickerPacksLoaded(packs));
                }
                Err(err) => {
                    warn!("Failed to fetch owned sticker packs: {err:#}");
                }
            }
        });
    }

    async fn refresh_chats(&self) {
        // 1. Emit cached SQLite chats immediately for instant UI responsiveness.
        self.emit_cached_chats().await;

        // 2. Fetch fresh chats from the LINE backend and upsert into SQLite.
        match self.backend.fetch_chats().await {
            Ok(fresh_chats) => {
                let to_persist = fresh_chats.clone();
                if let Err(err) = self
                    .with_store(move |s| s.upsert_chats(&to_persist))
                    .await
                {
                    self.emit(BackendEvent::ErrorToast(format!(
                        "Failed to save chats locally: {err}"
                    )));
                    return;
                }

                match self.with_store(|s| s.list_chats()).await {
                    Ok(updated) => {
                        self.spawn_avatar_downloads(&updated);
                        self.emit(BackendEvent::ChatsLoaded(updated));
                    }
                    Err(err) => {
                        self.emit(BackendEvent::ErrorToast(format!(
                            "Failed to read updated chats: {err}"
                        )));
                    }
                }
            }
            Err(err) => {
                self.emit(BackendEvent::ErrorToast(format!(
                    "Failed to refresh chats: {err}"
                )));
            }
        }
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
            tokio::spawn(async move {
                let _guard = ClaimGuard::new(ctx.media.clone(), key.clone());
                match ctx.media.ensure_avatar(&chat_mid, &url).await {
                    Ok(local_path) => {
                        let mid_clone = chat_mid.clone();
                        let path_clone = local_path.clone();
                        if let Err(err) = ctx
                            .with_store(move |s| s.update_avatar_local_path(&mid_clone, &path_clone))
                            .await
                        {
                            warn!("Failed to persist avatar path for {chat_mid}: {err}");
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

    fn spawn_media_downloads_for_messages(&self, messages: &[ChatMessage]) {
        for msg in messages {
            self.spawn_media_download_for_message(msg);
        }
    }

    fn spawn_media_download_for_message(&self, msg: &ChatMessage) {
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
                tokio::spawn(async move {
                    let _guard = ClaimGuard::new(ctx.media.clone(), key.clone());
                    let path_res = if let Some(existing) = ctx.media.existing_image_path(&msg_id) {
                        Ok(existing)
                    } else {
                        match ctx.backend.download_image(&msg_id).await {
                            Ok(bytes) => ctx.media.save_image_bytes(&msg_id, &bytes).await,
                            Err(err) => Err(err),
                        }
                    };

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
                tokio::spawn(async move {
                    let _guard = ClaimGuard::new(ctx.media.clone(), key.clone());
                    match ctx.media.ensure_sticker(&sticker_id_owned).await {
                        Ok(local_path) => {
                            let id_clone = db_msg_id.clone();
                            let path_clone = local_path.clone();
                            if let Err(err) = ctx
                                .with_store(move |s| s.update_media_local_path(&id_clone, &path_clone))
                                .await
                            {
                                warn!("Failed to persist sticker path for {db_msg_id}: {err}");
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
                tokio::spawn(async move {
                    let _guard = ClaimGuard::new(ctx.media.clone(), key.clone());
                    let path_res =
                        if let Some(existing) = ctx.media.existing_video_preview_path(&msg_id) {
                            Ok(existing)
                        } else {
                            match ctx.backend.download_media(&msg_id, true).await {
                                Ok(bytes) => ctx.media.save_video_preview(&msg_id, &bytes).await,
                                Err(err) => Err(err),
                            }
                        };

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

/// Spawn the async backend worker loop on `rt` and return a [`BridgeHandle`] for the UI thread.
pub fn spawn_backend(
    rt: &tokio::runtime::Handle,
    backend: Arc<dyn LineBackend>,
    paths: AppPaths,
    repaint: Arc<dyn Fn() + Send + Sync>,
) -> Result<BridgeHandle> {
    paths.ensure_dirs()?;
    let store = SqliteStore::open(&paths.db_path)?;
    let media = MediaCacheManager::new(paths)?;

    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<UiCommand>();
    let (evt_tx, evt_rx) = std::sync::mpsc::channel::<BackendEvent>();
    let (incoming_tx, mut incoming_rx) = mpsc::unbounded_channel::<ChatMessage>();

    let ctx = WorkerCtx {
        backend,
        store: Arc::new(StdMutex::new(store)),
        media,
        evt_tx,
        repaint,
        incoming_tx,
    };

    rt.spawn(async move {
        let mut active_chat_mid: Option<String> = None;

        loop {
            tokio::select! {
                maybe_cmd = cmd_rx.recv() => {
                    let Some(cmd) = maybe_cmd else {
                        break;
                    };
                    handle_command(&ctx, &mut active_chat_mid, cmd).await;
                }
                maybe_msg = incoming_rx.recv() => {
                    let Some(msg) = maybe_msg else {
                        continue;
                    };
                    handle_incoming_message(&ctx, active_chat_mid.as_deref(), msg).await;
                }
            }
        }
    });

    Ok(BridgeHandle { cmd_tx, evt_rx })
}

async fn handle_command(ctx: &WorkerCtx, active_chat_mid: &mut Option<String>, cmd: UiCommand) {
    match cmd {
        UiCommand::RestoreSession => {
            ctx.emit(BackendEvent::AuthStateChanged(AuthState::Initializing));
            if let Ok(cached) = ctx.with_store(|s| s.list_chats()).await {
                if !cached.is_empty() {
                    ctx.emit(BackendEvent::ChatsLoaded(cached));
                }
            }

            match ctx.backend.restore_session().await {
                Ok(Some(profile)) => {
                    ctx.emit(BackendEvent::AuthStateChanged(AuthState::LoggedIn {
                        my_mid: profile.my_mid,
                        display_name: profile.display_name,
                    }));
                    ctx.emit_saved_tabs().await;
                    ctx.spawn_refresh_sticker_packs();
                    if let Err(err) = ctx.backend.start_listening(ctx.incoming_tx.clone()).await {
                        ctx.emit(BackendEvent::ErrorToast(format!(
                            "Failed to start real-time listener: {err}"
                        )));
                    }
                    ctx.refresh_chats().await;
                }
                Ok(None) => {
                    ctx.emit(BackendEvent::AuthStateChanged(AuthState::LoggedOut));
                }
                Err(err) => {
                    ctx.emit(BackendEvent::AuthStateChanged(AuthState::LoggedOut));
                    ctx.emit(BackendEvent::ErrorToast(format!(
                        "Session restoration failed: {err}"
                    )));
                }
            }
        }

        UiCommand::StartQrLogin => {
            ctx.emit(BackendEvent::AuthStateChanged(AuthState::WaitingForQrScan));
            let worker = ctx.clone();
            tokio::spawn(async move {
                let last_qr_url = Arc::new(StdMutex::new(String::new()));

                let qr_ctx = worker.clone();
                let qr_url_store = Arc::clone(&last_qr_url);
                let on_qr = Arc::new(move |url: String| {
                    if let Ok(mut guard) = qr_url_store.lock() {
                        *guard = url.clone();
                    }
                    qr_ctx.emit(BackendEvent::QrChallengeUpdated { url, pin: None });
                });

                let pin_ctx = worker.clone();
                let pin_url_store = Arc::clone(&last_qr_url);
                let on_pin = Arc::new(move |pin: String| {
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
                        worker.emit(BackendEvent::AuthStateChanged(AuthState::LoggedIn {
                            my_mid: profile.my_mid,
                            display_name: profile.display_name,
                        }));
                        worker.emit_saved_tabs().await;
                        worker.spawn_refresh_sticker_packs();
                        if let Err(err) = worker
                            .backend
                            .start_listening(worker.incoming_tx.clone())
                            .await
                        {
                            worker.emit(BackendEvent::ErrorToast(format!(
                                "Failed to start real-time listener: {err}"
                            )));
                        }
                        worker.refresh_chats().await;
                    }
                    Err(err) => {
                        let msg = err.to_string();
                        worker.emit(BackendEvent::AuthStateChanged(AuthState::Error(msg.clone())));
                        worker.emit(BackendEvent::ErrorToast(format!("QR login failed: {msg}")));
                    }
                }
            });
        }

        UiCommand::RefreshChats => {
            ctx.refresh_chats().await;
        }

        UiCommand::SelectChat { chat_mid } => {
            *active_chat_mid = Some(chat_mid.clone());

            let mid_for_read = chat_mid.clone();
            if let Err(err) = ctx.with_store(move |s| s.mark_chat_read(&mid_for_read)).await {
                warn!("Failed to mark chat {chat_mid} read: {err}");
            }
            ctx.emit_cached_chats().await;

            // Emit cached messages immediately.
            let mid_for_cache = chat_mid.clone();
            match ctx
                .with_store(move |s| s.list_messages_paged(&mid_for_cache, None, 50))
                .await
            {
                Ok(cached) => {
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

            // Fetch fresh messages from backend, persist, emit, and hydrate media.
            match ctx.backend.fetch_recent_messages(&chat_mid, 50).await {
                Ok(fresh) => {
                    let to_upsert = fresh.clone();
                    if let Err(err) = ctx
                        .with_store(move |s| s.upsert_messages(&to_upsert))
                        .await
                    {
                        ctx.emit(BackendEvent::ErrorToast(format!(
                            "Failed to cache messages locally: {err}"
                        )));
                        return;
                    }

                    let mid_for_reload = chat_mid.clone();
                    match ctx
                        .with_store(move |s| s.list_messages_paged(&mid_for_reload, None, 50))
                        .await
                    {
                        Ok(updated) => {
                            ctx.spawn_media_downloads_for_messages(&updated);
                            ctx.emit(BackendEvent::MessagesLoaded {
                                chat_mid,
                                messages: updated,
                                prepend: false,
                            });
                            ctx.emit_cached_chats().await;
                        }
                        Err(err) => {
                            ctx.emit(BackendEvent::ErrorToast(format!(
                                "Failed to reload cached messages: {err}"
                            )));
                        }
                    }
                }
                Err(err) => {
                    ctx.emit(BackendEvent::ErrorToast(format!(
                        "Failed to fetch recent messages: {err}"
                    )));
                }
            }
        }

        UiCommand::ClearActiveChat => {
            *active_chat_mid = None;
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
                    ctx.spawn_media_downloads_for_messages(&older);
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

        UiCommand::SendText { chat_mid, text } => {
            let worker = ctx.clone();
            tokio::spawn(async move {
                match worker.backend.send_text(&chat_mid, &text).await {
                    Ok(msg) => {
                        let to_save = msg.clone();
                        if let Err(err) = worker.with_store(move |s| s.upsert_message(&to_save)).await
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
        }

        UiCommand::SendImage {
            chat_mid,
            file_path,
        } => {
            ctx.emit(BackendEvent::InfoToast("กำลังส่งรูปภาพ...".to_string()));
            let worker = ctx.clone();
            tokio::spawn(async move {
                match worker.backend.send_image(&chat_mid, &file_path).await {
                    Ok(mut msg) => {
                        let mut cached_path_opt = None;
                        match worker.media.copy_outgoing_image(&msg.id, &file_path).await {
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
                        if let Err(err) = worker.with_store(move |s| s.upsert_message(&to_save)).await
                        {
                            warn!("Failed to store outgoing image message: {err}");
                        }
                        if let Some(cached_path) = cached_path_opt {
                            worker.emit(BackendEvent::MediaReady {
                                key: format!("img:{}", msg.id),
                                local_path: cached_path,
                            });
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
            tokio::spawn(async move {
                match worker.backend.send_file(&chat_mid, &file_path).await {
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
                                    .and_then(|n| n.to_str())
                                    .filter(|s| !s.is_empty())
                                    .unwrap_or("file")
                                    .to_string(),
                                0,
                            ),
                        };

                        let mut cached_path_opt = None;
                        match tokio::fs::read(&file_path).await {
                            Ok(bytes) if !bytes.is_empty() => {
                                match worker
                                    .media
                                    .save_media_file(
                                        &msg.id,
                                        MediaKind::File,
                                        Some(&file_name),
                                        &bytes,
                                    )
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
                        if let Err(err) = worker.with_store(move |s| s.upsert_message(&to_save)).await
                        {
                            warn!("Failed to store outgoing file message: {err}");
                        }
                        if let Some(cached_path) = cached_path_opt {
                            worker.emit(BackendEvent::MediaReady {
                                key: format!("media:{}", msg.id),
                                local_path: cached_path,
                            });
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
            tokio::spawn(async move {
                match worker
                    .backend
                    .send_sticker(
                        &chat_mid,
                        &package_id,
                        &sticker_id,
                        &version,
                        stkopt.as_deref(),
                    )
                    .await
                {
                    Ok(mut msg) => {
                        let cached_sticker = worker.media.sticker_cache_path(&sticker_id);
                        if std::fs::metadata(&cached_sticker)
                            .map(|m| m.is_file() && m.len() > 0)
                            .unwrap_or(false)
                        {
                            msg.content = MessageContent::Sticker {
                                package_id: package_id.clone(),
                                sticker_id: sticker_id.clone(),
                                local_path: Some(cached_sticker),
                            };
                        }
                        let to_save = msg.clone();
                        if let Err(err) = worker.with_store(move |s| s.upsert_message(&to_save)).await
                        {
                            warn!("Failed to store outgoing sticker message: {err}");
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
            if std::fs::metadata(&cached)
                .map(|m| m.is_file() && m.len() > 0)
                .unwrap_or(false)
            {
                ctx.emit(BackendEvent::MediaReady {
                    key,
                    local_path: cached,
                });
                return;
            }

            if !ctx.media.try_claim(&key) {
                return;
            }
            let worker = ctx.clone();
            tokio::spawn(async move {
                let _guard = ClaimGuard::new(worker.media.clone(), key.clone());
                match worker.media.ensure_sticker(&sticker_id).await {
                    Ok(local_path) => {
                        worker.emit(BackendEvent::MediaReady { key, local_path });
                    }
                    Err(err) => {
                        warn!("Failed to prefetch sticker {sticker_id}: {err}");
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
            if message_id.is_empty() {
                return;
            }
            let key = format!("media:{message_id}");
            if !ctx.media.try_claim(&key) {
                return;
            }
            let worker = ctx.clone();
            tokio::spawn(async move {
                let _guard = ClaimGuard::new(worker.media.clone(), key.clone());
                let path_res = if let Some(existing) = worker.media.existing_media_file_path(
                    &message_id,
                    kind,
                    suggested_filename.as_deref(),
                ) {
                    Ok(existing)
                } else {
                    match worker.backend.download_media(&message_id, false).await {
                        Ok(bytes) => {
                            worker
                                .media
                                .save_media_file(
                                    &message_id,
                                    kind,
                                    suggested_filename.as_deref(),
                                    &bytes,
                                )
                                .await
                        }
                        Err(err) => Err(err),
                    }
                };

                match path_res {
                    Ok(local_path) => {
                        let id_clone = message_id.clone();
                        let path_clone = local_path.clone();
                        if let Err(err) = worker
                            .with_store(move |s| s.update_media_local_path(&id_clone, &path_clone))
                            .await
                        {
                            warn!("Failed to persist downloaded media path for {message_id}: {err}");
                        }
                        worker.emit(BackendEvent::MediaReady {
                            key,
                            local_path: local_path.clone(),
                        });
                        if open_after {
                            if let Err(err) = std::process::Command::new("xdg-open")
                                .arg(&local_path)
                                .spawn()
                            {
                                warn!("Failed to open {} with xdg-open: {err}", local_path.display());
                                worker.emit(BackendEvent::ErrorToast(format!(
                                    "เปิดไฟล์ไม่สำเร็จ: {err}"
                                )));
                            }
                        }
                    }
                    Err(err) => {
                        warn!("Failed to download media {message_id}: {err}");
                        worker.emit(BackendEvent::ErrorToast(format!(
                            "ดาวน์โหลดไฟล์ไม่สำเร็จ: {err}"
                        )));
                    }
                }
            });
        }

        UiCommand::SearchLocal { query } => {
            match ctx
                .with_store(move |s| s.search_messages(&query, 30))
                .await
            {
                Ok(hits) => ctx.emit(BackendEvent::SearchResults(hits)),
                Err(err) => {
                    ctx.emit(BackendEvent::ErrorToast(format!(
                        "Local search failed: {err}"
                    )));
                }
            }
        }

        UiCommand::Logout => {
            *active_chat_mid = None;
            if let Err(err) = ctx.backend.logout().await {
                ctx.emit(BackendEvent::ErrorToast(format!(
                    "Logout warning: {err}"
                )));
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

async fn handle_incoming_message(
    ctx: &WorkerCtx,
    active_chat_mid: Option<&str>,
    msg: ChatMessage,
) {
    let should_increment_unread =
        !msg.is_outgoing && active_chat_mid != Some(msg.chat_mid.as_str());
    let chat_mid = msg.chat_mid.clone();
    let is_incoming_unsupported = matches!(msg.content, MessageContent::Unsupported(_));
    let to_save = msg.clone();

    let effective_msg = match ctx
        .with_store(move |s| {
            let preserved = if is_incoming_unsupported && !to_save.id.is_empty() {
                s.get_message_by_id(&to_save.id)?
                    .filter(|existing| !matches!(existing.content, MessageContent::Unsupported(_)))
            } else {
                None
            };
            s.upsert_message(&to_save)?;
            if should_increment_unread {
                s.increment_unread(&chat_mid)?;
            }
            Ok(preserved)
        })
        .await
    {
        Ok(Some(existing)) => existing,
        Ok(None) => msg,
        Err(err) => {
            warn!("Failed to persist incoming message: {err}");
            msg
        }
    };

    ctx.spawn_media_download_for_message(&effective_msg);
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
        let store = SqliteStore::open(&paths.db_path)?;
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

        // Verify mock image gets downloaded and cached locally.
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
        assert!(logged_out, "expected LoggedOut and empty ChatsLoaded, got {events:?}");

        let store = SqliteStore::open(&paths.db_path)?;
        assert!(store.list_chats()?.is_empty());

        Ok(())
    }

    #[tokio::test]
    async fn prefetch_sticker_emits_media_ready_when_cached_on_disk() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let paths = test_paths(tmp.path());
        paths.ensure_dirs()?;

        let cached_file = paths.stickers_dir.join("1988.png");
        std::fs::write(&cached_file, b"\x89PNG\r\n\x1a\nmock")?;

        let backend: Arc<dyn LineBackend> = Arc::new(MockLineBackend::new(true));
        let bridge = spawn_backend(
            &tokio::runtime::Handle::current(),
            backend,
            paths,
            Arc::new(|| {}),
        )?;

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

            bridge.send(UiCommand::SaveOpenTabs {
                json: saved_json.to_string(),
            });

            // Wait until the async worker writes the metadata into SQLite.
            let deadline = Instant::now() + Duration::from_secs(2);
            let mut stored = None;
            while Instant::now() < deadline {
                let store = SqliteStore::open(&paths.db_path)?;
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
                                    && p.starts_with(&paths.files_dir)
                                    && p.exists()
                            )
                )
            });
            let has_media_ready = evts.iter().any(|e| {
                matches!(
                    e,
                    BackendEvent::MediaReady { key, local_path }
                        if key.starts_with("media:")
                            && local_path.starts_with(&paths.files_dir)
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
        let store = SqliteStore::open(&paths.db_path)?;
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
                assert!(p.starts_with(&paths.files_dir));
                assert_eq!(std::fs::read(p)?, payload);
            }
            other => anyhow::bail!("unexpected stored content: {other:?}"),
        }

        Ok(())
    }

    #[tokio::test]
    async fn refresh_sticker_packs_and_send_sticker_persists_outgoing_message() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let paths = test_paths(tmp.path());
        paths.ensure_dirs()?;
        // Pre-populate sticker 4 on disk so offline tests never hit the network.
        let cached_file = paths.stickers_dir.join("4.png");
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
        assert!(sent, "expected outgoing Sticker MessageReceived, got {events:?}");

        let store = SqliteStore::open(&paths.db_path)?;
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
}
