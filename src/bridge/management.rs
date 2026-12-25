use super::{BackendEvent, ClaimGuard, SqliteStore, WorkerCtx};
use crate::domain::{
    Attachment, ChatMessage, DownloadState, ExportFormat, MediaKind, MessageContent,
};
use anyhow::{ensure, Context, Result};
use std::{
    collections::{HashMap, HashSet},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex, MutexGuard,
    },
};
use tokio::sync::oneshot;

type DownloadEntry = (u64, oneshot::Sender<()>);

#[derive(Clone, Default)]
pub(super) struct Downloads {
    entries: Arc<Mutex<HashMap<String, DownloadEntry>>>,
    next_token: Arc<AtomicU64>,
}

impl Downloads {
    fn lock(&self) -> MutexGuard<'_, HashMap<String, DownloadEntry>> {
        match self.entries.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    pub fn insert(&self, key: String, tx: oneshot::Sender<()>) -> u64 {
        let token = self.next_token.fetch_add(1, Ordering::Relaxed) + 1;
        self.lock().insert(key, (token, tx));
        token
    }

    pub fn remove(&self, key: &str, token: u64) {
        let mut map = self.lock();
        if map.get(key).is_some_and(|(stored, _)| *stored == token) {
            map.remove(key);
        }
    }

    pub fn cancel(&self, id: &str) {
        let mut to_cancel = Vec::new();
        {
            let mut map = self.lock();
            if let Some((_, tx)) = map.remove(id) {
                to_cancel.push(tx);
            }
            let img_key = format!("img:{id}");
            if let Some((_, tx)) = map.remove(&img_key) {
                to_cancel.push(tx);
            }
            let media_key = format!("media:{id}");
            if let Some((_, tx)) = map.remove(&media_key) {
                to_cancel.push(tx);
            }
        }
        for tx in to_cancel {
            let _ = tx.send(());
        }
    }

    pub fn cancel_all(&self) {
        let senders: Vec<_> = self.lock().drain().map(|(_, (_, tx))| tx).collect();
        for tx in senders {
            let _ = tx.send(());
        }
    }
}

struct DownloadGuard {
    downloads: Downloads,
    key: String,
    token: u64,
}

impl DownloadGuard {
    fn new(downloads: Downloads, key: String, tx: oneshot::Sender<()>) -> Self {
        let token = downloads.insert(key.clone(), tx);
        Self {
            downloads,
            key,
            token,
        }
    }
}

impl Drop for DownloadGuard {
    fn drop(&mut self) {
        self.downloads.remove(&self.key, self.token);
    }
}

impl WorkerCtx {
    fn progress(&self, a: &Attachment, state: DownloadState) {
        self.emit(BackendEvent::DownloadChanged {
            attachment: a.clone(),
            state,
        });
    }

    async fn fetch_bytes(&self, a: &Attachment, report: bool) -> Result<Vec<u8>> {
        let _permit = self.media_download_sem.acquire().await?;
        if report {
            self.progress(a, DownloadState::Downloading);
        }
        self.hydrate_raw_media_meta(&a.id).await?;
        self.backend.download_media(&a.id, false).await
    }

    pub(super) fn download(&self, a: Attachment, open_after: bool) {
        if a.id.is_empty() {
            return;
        }
        let key = format!(
            "{}:{}",
            if a.kind == MediaKind::Image {
                "img"
            } else {
                "media"
            },
            a.id
        );
        if !self.media.try_claim(&key) {
            self.emit(BackendEvent::InfoToast("กำลังดาวน์โหลดรายการนี้อยู่".into()));
            return;
        }
        let (tx, mut cancel) = oneshot::channel();
        let dl_guard = DownloadGuard::new(self.downloads.clone(), key.clone(), tx);
        let epoch = self.cache_epoch.load(Ordering::Acquire);
        let worker = self.clone();
        let session = self.session.subscribe();
        self.progress(&a, DownloadState::Queued);
        tokio::spawn(async move {
            let guard = ClaimGuard::new(worker.media.clone(), key.clone());
            let _dl_guard = dl_guard;
            let result = async {
                if let Some(path) =
                    worker
                        .media
                        .existing_media_file_path(&a.id, a.kind, a.filename.as_deref())
                {
                    return Ok(Some(path));
                }
                let bytes = tokio::select! {
                    biased;
                    _ = &mut cancel => return Ok(None),
                    data = worker.fetch_bytes(&a, true) => data?,
                };
                if worker.cache_epoch.load(Ordering::Acquire) != epoch {
                    return Ok(None);
                }
                worker.progress(&a, DownloadState::Saving);
                let path = worker
                    .media
                    .save_media_file(&a.id, a.kind, a.filename.as_deref(), &bytes)
                    .await?;
                Ok::<_, anyhow::Error>(Some(path))
            }
            .await;
            drop(_dl_guard);
            drop(guard);
            if session.has_changed().unwrap_or(true) {
                return;
            }
            match result {
                Ok(Some(path)) => {
                    if worker.cache_epoch.load(Ordering::Acquire) != epoch {
                        worker.progress(&a, DownloadState::Cancelled);
                        return;
                    }
                    let id = a.id.clone();
                    let dest = path.clone();
                    if let Err(err) = worker
                        .with_store(move |s| s.update_media_local_path(&id, &dest))
                        .await
                    {
                        tracing::warn!("Failed to cache download path: {err}");
                    }
                    if session.has_changed().unwrap_or(true)
                        || worker.cache_epoch.load(Ordering::Acquire) != epoch
                    {
                        worker.progress(&a, DownloadState::Cancelled);
                        return;
                    }
                    worker.emit(BackendEvent::MediaReady {
                        key,
                        local_path: path.clone(),
                    });
                    worker.progress(&a, DownloadState::Completed(path.clone()));
                    if open_after && !worker.concealed.load(Ordering::Acquire) {
                        let path_to_open = path.clone();
                        let open_res = tokio::task::spawn_blocking(move || {
                            crate::media::open_path_safely(&path_to_open)
                        })
                        .await;
                        if !session.has_changed().unwrap_or(true) {
                            match open_res {
                                Ok(Ok(crate::media::OpenFileOutcome::Opened)) => {}
                                Ok(Ok(crate::media::OpenFileOutcome::OpenedParentForSafety(
                                    ext,
                                ))) => {
                                    worker.emit(BackendEvent::InfoToast(format!(
                                        "เปิดโฟลเดอร์แทนเพื่อความปลอดภัย (ไฟล์ชนิด .{ext})"
                                    )));
                                }
                                Ok(Err(err)) => {
                                    worker.emit(BackendEvent::ErrorToast(format!(
                                        "เปิดไฟล์ไม่ได้ {err}"
                                    )));
                                }
                                Err(err) => {
                                    worker.emit(BackendEvent::ErrorToast(format!(
                                        "เปิดไฟล์ไม่ได้ {err}"
                                    )));
                                }
                            }
                        }
                    }
                }
                Ok(None) => worker.progress(&a, DownloadState::Cancelled),
                Err(err) => {
                    worker.progress(&a, DownloadState::Failed(err.to_string()));
                    worker.emit(BackendEvent::ErrorToast(format!("ดาวน์โหลดไม่สำเร็จ {err}")));
                }
            }
        });
    }

    pub(super) async fn save_media_to_dest(
        &self,
        a: Attachment,
        cached_path: Option<std::path::PathBuf>,
        dest: std::path::PathBuf,
        session: &tokio::sync::watch::Receiver<()>,
    ) {
        let epoch = self.cache_epoch.load(Ordering::Acquire);
        let existing = cached_path
            .filter(|p| crate::media::is_non_empty_file(p))
            .or_else(|| {
                if a.id.is_empty() {
                    None
                } else {
                    self.media
                        .existing_media_file_path(&a.id, a.kind, a.filename.as_deref())
                }
            });

        let src_path = match existing {
            Some(src) => src,
            None => {
                if a.id.is_empty() {
                    if !session.has_changed().unwrap_or(true) {
                        self.emit(BackendEvent::ErrorToast(
                            "ไม่พบไฟล์ต้นทางสำหรับบันทึก".into(),
                        ));
                    }
                    return;
                }
                let key = format!(
                    "{}:{}",
                    if a.kind == MediaKind::Image {
                        "img"
                    } else {
                        "media"
                    },
                    a.id
                );
                if !self.media.try_claim(&key) {
                    if !session.has_changed().unwrap_or(true) {
                        self.emit(BackendEvent::InfoToast(
                            "กำลังดาวน์โหลดรายการนี้อยู่ กรุณารอสักครู่แล้วลองบันทึกอีกครั้ง"
                                .into(),
                        ));
                    }
                    return;
                }
                let (tx, mut cancel) = oneshot::channel();
                let dl_guard = DownloadGuard::new(self.downloads.clone(), key.clone(), tx);
                let guard = ClaimGuard::new(self.media.clone(), key.clone());
                self.progress(&a, DownloadState::Queued);
                let result = async {
                    let bytes = tokio::select! {
                        biased;
                        _ = &mut cancel => return Ok(None),
                        data = self.fetch_bytes(&a, true) => data?,
                    };
                    if self.cache_epoch.load(Ordering::Acquire) != epoch {
                        return Ok(None);
                    }
                    self.progress(&a, DownloadState::Saving);
                    let path = self
                        .media
                        .save_media_file(&a.id, a.kind, a.filename.as_deref(), &bytes)
                        .await?;
                    Ok::<_, anyhow::Error>(Some(path))
                }
                .await;
                drop(dl_guard);
                drop(guard);
                if session.has_changed().unwrap_or(true) {
                    return;
                }
                match result {
                    Ok(Some(cached)) => {
                        if self.cache_epoch.load(Ordering::Acquire) != epoch {
                            self.progress(&a, DownloadState::Cancelled);
                            return;
                        }
                        let id = a.id.clone();
                        let cache_dest = cached.clone();
                        if let Err(err) = self
                            .with_store(move |s| s.update_media_local_path(&id, &cache_dest))
                            .await
                        {
                            tracing::warn!("Failed to cache download path before save-as: {err}");
                        }
                        if session.has_changed().unwrap_or(true)
                            || self.cache_epoch.load(Ordering::Acquire) != epoch
                        {
                            self.progress(&a, DownloadState::Cancelled);
                            return;
                        }
                        self.emit(BackendEvent::MediaReady {
                            key,
                            local_path: cached.clone(),
                        });
                        self.progress(&a, DownloadState::Completed(cached.clone()));
                        cached
                    }
                    Ok(None) => {
                        self.progress(&a, DownloadState::Cancelled);
                        return;
                    }
                    Err(err) => {
                        self.progress(&a, DownloadState::Failed(err.to_string()));
                        self.emit(BackendEvent::ErrorToast(format!(
                            "บันทึกไฟล์ไม่สำเร็จ: {err}"
                        )));
                        return;
                    }
                }
            }
        };

        if session.has_changed().unwrap_or(true) {
            return;
        }
        let dest_for_copy = dest.clone();
        let copy_res = tokio::task::spawn_blocking(move || {
            crate::media::copy_file_atomic(&src_path, &dest_for_copy)
        })
        .await;
        if session.has_changed().unwrap_or(true) {
            return;
        }
        let saved_name = dest
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "ไฟล์".to_string());
        match copy_res.context("save-as copy worker").and_then(|r| r) {
            Ok(()) => {
                self.emit(BackendEvent::InfoToast(format!(
                    "บันทึกไฟล์สำเร็จ: {saved_name}"
                )));
            }
            Err(err) => {
                self.emit(BackendEvent::ErrorToast(format!(
                    "บันทึกไฟล์ไม่สำเร็จ: {err}"
                )));
            }
        }
    }

    pub(super) fn save_media_as(&self, a: Attachment, cached_path: Option<std::path::PathBuf>) {
        if a.id.is_empty() && cached_path.is_none() {
            return;
        }
        let suggested = crate::media::suggested_save_filename(
            a.kind,
            &a.id,
            a.filename.as_deref(),
            cached_path.as_deref(),
        );
        let default_dir = crate::media::default_save_directory();
        self.emit(BackendEvent::InfoToast("กำลังเปิดหน้าต่างบันทึกไฟล์...".into()));
        let worker = self.clone();
        let session = self.session.subscribe();
        tokio::spawn(async move {
            let dialog = tokio::task::spawn_blocking(move || {
                let mut dlg = rfd::FileDialog::new().set_file_name(&suggested);
                if let Some(dir) = default_dir {
                    dlg = dlg.set_directory(dir);
                }
                dlg.save_file()
            })
            .await;
            let dest = match dialog {
                Ok(Some(path)) => path,
                Ok(None) => return,
                Err(err) => {
                    if !session.has_changed().unwrap_or(true) {
                        worker.emit(BackendEvent::ErrorToast(format!("เลือกไฟล์ไม่ได้ {err}")));
                    }
                    return;
                }
            };
            if session.has_changed().unwrap_or(true) {
                return;
            }
            worker
                .save_media_to_dest(a, cached_path, dest, &session)
                .await;
        });
    }

    pub(super) fn export(&self, mid: String, format: ExportFormat) {
        let worker = self.clone();
        let session = self.session.subscribe();
        tokio::spawn(async move {
            let ext = format.extension();
            let dialog = tokio::task::spawn_blocking(move || {
                rfd::FileDialog::new()
                    .add_filter(ext, &[ext])
                    .set_file_name(format!(
                        "LINE_NUX-{}.{}",
                        chrono::Local::now().format("%Y%m%d-%H%M%S"),
                        ext
                    ))
                    .save_file()
            })
            .await;
            let mut path = match dialog {
                Ok(Some(path)) => path,
                Ok(None) => return,
                Err(err) => {
                    worker.emit(BackendEvent::ErrorToast(format!("เลือกไฟล์ไม่ได้ {err}")));
                    return;
                }
            };
            if session.has_changed().unwrap_or(true) {
                return;
            }
            let suffix = format!(".{ext}");
            let has_ext = path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.to_ascii_lowercase().ends_with(&suffix.to_ascii_lowercase()));
            if !has_ext {
                let mut os = path.into_os_string();
                os.push(&suffix);
                path = std::path::PathBuf::from(os);
            }
            if !path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case(ext))
            {
                worker.emit(BackendEvent::ErrorToast(format!(
                    "โปรดตั้งชื่อไฟล์ให้ลงท้ายด้วย .{ext}"
                )));
                return;
            }
            let db = worker.db_path.clone();
            let retired = worker.retired.clone();
            let result = tokio::task::spawn_blocking(move || {
                ensure!(!retired.load(Ordering::Acquire), "session ended");
                ensure!(!path.exists(), "ไฟล์นี้มีอยู่แล้ว โปรดเลือกชื่อใหม่");
                SqliteStore::open_read_only(&db)?.export_chat(&mid, format, &path)
            })
            .await;
            if session.has_changed().unwrap_or(true) {
                return;
            }
            match result.context("export worker").and_then(|r| r) {
                Ok(n) => worker.emit(BackendEvent::InfoToast(format!("ส่งออกแล้ว {n} ข้อความ"))),
                Err(err) => worker.emit(BackendEvent::ErrorToast(format!("ส่งออกไม่ได้ {err}"))),
            }
        });
    }

    async fn forward_one(&self, mid: &str, m: &ChatMessage) -> Result<ChatMessage> {
        ensure!(m.can_forward(), "ไม่สามารถส่งต่อข้อความนี้");
        if let MessageContent::Text(text) = &m.content {
            return self.backend.send_text(mid, text, None).await;
        }
        let a = m.attachment().context("missing attachment")?;
        let epoch = self.cache_epoch.load(Ordering::Acquire);
        // Only use the attachment cache or original LINE payload; never trust a path from the UI.
        let mut _fallback_tmp_dir: Option<tempfile::TempDir> = None;
        let cached = match self
            .media
            .existing_media_file_path(&a.id, a.kind, a.filename.as_deref())
        {
            Some(path) => path,
            None => {
                let key = format!(
                    "{}:{}",
                    if a.kind == MediaKind::Image {
                        "img"
                    } else {
                        "media"
                    },
                    a.id
                );
                if self.media.try_claim(&key) {
                    let _guard = ClaimGuard::new(self.media.clone(), key);
                    if let Some(path) =
                        self.media
                            .existing_media_file_path(&a.id, a.kind, a.filename.as_deref())
                    {
                        path
                    } else {
                        let bytes = self.fetch_bytes(&a, false).await?;
                        if self.cache_epoch.load(Ordering::Acquire) == epoch {
                            self.media
                                .save_media_file(&a.id, a.kind, a.filename.as_deref(), &bytes)
                                .await?
                        } else {
                            let tmp = tempfile::tempdir()?;
                            let tmp_path = tmp.path().join("forward.bin");
                            tokio::fs::write(&tmp_path, &bytes).await?;
                            _fallback_tmp_dir = Some(tmp);
                            tmp_path
                        }
                    }
                } else {
                    // Another download owns the cache key; use an isolated temp copy to avoid racing.
                    let bytes = self.fetch_bytes(&a, false).await?;
                    let tmp = tempfile::tempdir()?;
                    let tmp_path = tmp.path().join("forward.bin");
                    tokio::fs::write(&tmp_path, &bytes).await?;
                    _fallback_tmp_dir = Some(tmp);
                    tmp_path
                }
            }
        };
        if a.kind == MediaKind::Image {
            let mut sent = self.backend.send_image(mid, &cached).await?;
            let final_local = if self.cache_epoch.load(Ordering::Acquire) == epoch {
                match self.media.copy_outgoing_image(&sent.id, &cached).await {
                    Ok(p) => Some(p),
                    Err(_) => _fallback_tmp_dir.is_none().then_some(cached),
                }
            } else {
                None
            };
            if let MessageContent::Image { local_path, .. } = &mut sent.content {
                *local_path = final_local;
            }
            return Ok(sent);
        }
        let dir = tempfile::tempdir()?;
        let filename = match a.kind {
            MediaKind::Video => "video.mp4".into(),
            MediaKind::Audio => "audio.m4a".into(),
            _ => a
                .filename
                .as_deref()
                .and_then(crate::media::sanitize_save_filename)
                .unwrap_or_else(|| "file.bin".into()),
        };
        let path = dir.path().join(&filename);
        tokio::fs::copy(&cached, &path).await?;
        let mut sent = self.backend.send_file(mid, &path).await?;
        let final_local = if self.cache_epoch.load(Ordering::Acquire) == epoch {
            let dest = self
                .media
                .media_file_path(&sent.id, MediaKind::File, Some(&filename));
            let src_copy = cached.clone();
            let dest_copy = dest.clone();
            match tokio::task::spawn_blocking(move || {
                crate::media::copy_file_atomic(&src_copy, &dest_copy)
            })
            .await
            {
                Ok(Ok(())) if self.cache_epoch.load(Ordering::Acquire) == epoch => Some(dest),
                _ => _fallback_tmp_dir.is_none().then_some(cached),
            }
        } else {
            None
        };
        if let MessageContent::File { local_path, .. } = &mut sent.content {
            *local_path = final_local;
        }
        Ok(sent)
    }

    pub(super) fn forward(&self, source: String, ids: Vec<String>, recipients: Vec<String>) {
        let worker = self.clone();
        let mut session = self.session.subscribe();
        tokio::spawn(async move {
            let mut seen = HashSet::new();
            let mut sent = 0;
            let mut failed = Vec::new();
            for room in recipients {
                if room == source || !seen.insert(room.clone()) {
                    continue;
                }
                let mut unique = HashSet::new();
                for id in &ids {
                    if !unique.insert(id) {
                        continue;
                    }
                    let msg_id = id.clone();
                    let Ok(Some(msg)) = worker
                        .with_store(move |s| s.get_message_by_id(&msg_id))
                        .await
                    else {
                        failed.push(room.clone());
                        continue;
                    };
                    if msg.chat_mid != source || !msg.can_forward() {
                        failed.push(room.clone());
                        continue;
                    }
                    let result = tokio::select! {
                        biased;
                        _=session.changed()=>return,
                        result=worker.forward_one(&room,&msg)=>result,
                    };
                    match result {
                        Ok(out) => {
                            let copy = out.clone();
                            if let Err(err) =
                                worker.with_store(move |s| s.upsert_message(&copy)).await
                            {
                                tracing::warn!("Forward history error: {err}");
                            }
                            if session.has_changed().unwrap_or(true) {
                                return;
                            }
                            worker
                                .persist_raw_media_metas(std::slice::from_ref(&out))
                                .await;
                            if session.has_changed().unwrap_or(true) {
                                return;
                            }
                            worker.emit(BackendEvent::MessageReceived(out));
                            sent += 1;
                        }
                        Err(err) => {
                            tracing::warn!("Forward failed: {err}");
                            failed.push(room.clone());
                        }
                    }
                }
            }
            if session.has_changed().unwrap_or(true) {
                return;
            }
            worker.emit_cached_chats().await;
            worker.emit(BackendEvent::ForwardFinished { sent, failed });
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn download_guard_cleans_up_on_drop_and_cancel_all_notifies_all() {
        let downloads = Downloads::default();
        let (tx1, rx1) = oneshot::channel();
        let (tx2, rx2) = oneshot::channel();
        {
            let _g1 = DownloadGuard::new(downloads.clone(), "d1".into(), tx1);
            let _g2 = DownloadGuard::new(downloads.clone(), "d2".into(), tx2);
            assert_eq!(downloads.lock().len(), 2);
            downloads.cancel_all();
            assert!(rx1.await.is_ok());
            assert!(rx2.await.is_ok());
            assert!(downloads.lock().is_empty());
        }

        let (tx3, _rx3) = oneshot::channel();
        {
            let _g3 = DownloadGuard::new(downloads.clone(), "d3".into(), tx3);
            assert_eq!(downloads.lock().len(), 1);
        }
        assert!(downloads.lock().is_empty());
    }

    #[tokio::test]
    async fn downloads_keys_for_image_and_file_do_not_collide_and_cancel_matches_both() {
        let downloads = Downloads::default();
        let (tx_img, rx_img) = oneshot::channel();
        let (tx_media, rx_media) = oneshot::channel();

        let g_img = DownloadGuard::new(downloads.clone(), "img:msg_42".into(), tx_img);
        let _g_media = DownloadGuard::new(downloads.clone(), "media:msg_42".into(), tx_media);
        assert_eq!(downloads.lock().len(), 2);

        // Dropping img guard must NOT remove the sibling media guard.
        drop(g_img);
        assert_eq!(downloads.lock().len(), 1);
        assert!(downloads.lock().contains_key("media:msg_42"));
        assert!(rx_img.await.is_err());

        // Re-registering img:msg_42 and cancelling by raw message ID cancels both transfers.
        let (tx_img2, rx_img2) = oneshot::channel();
        let _g_img2 = DownloadGuard::new(downloads.clone(), "img:msg_42".into(), tx_img2);
        assert_eq!(downloads.lock().len(), 2);

        downloads.cancel("msg_42");
        assert!(rx_img2.await.is_ok());
        assert!(rx_media.await.is_ok());
        assert!(downloads.lock().is_empty());

        // Stale token drop must never clobber a newer entry under the same transfer key.
        let (tx_old, _rx_old) = oneshot::channel();
        let (tx_new, rx_new) = oneshot::channel();
        let g_old = DownloadGuard::new(downloads.clone(), "media:msg_99".into(), tx_old);
        let _g_new = DownloadGuard::new(downloads.clone(), "media:msg_99".into(), tx_new);
        drop(g_old);
        assert_eq!(downloads.lock().len(), 1);
        downloads.cancel("msg_99");
        assert!(rx_new.await.is_ok());
    }
}
