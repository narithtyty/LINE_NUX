use super::{BackendEvent, ClaimGuard, SqliteStore, WorkerCtx};
use crate::domain::{
    Attachment, ChatMessage, DownloadState, ExportFormat, MediaKind, MessageContent,
};
use anyhow::{ensure, Context, Result};
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex},
};
use tokio::sync::oneshot;

#[derive(Clone, Default)]
pub(super) struct Downloads(Arc<Mutex<HashMap<String, oneshot::Sender<()>>>>);

impl Downloads {
    pub fn cancel(&self, id: &str) {
        if let Some(tx) = self.0.lock().unwrap().remove(id) {
            let _ = tx.send(());
        }
    }
    pub fn clear(&self) {
        self.0.lock().unwrap().clear();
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
        self.downloads.0.lock().unwrap().insert(a.id.clone(), tx);
        let worker = self.clone();
        let session = self.session.subscribe();
        self.progress(&a, DownloadState::Queued);
        tokio::spawn(async move {
            let guard = ClaimGuard::new(worker.media.clone(), key.clone());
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
                    _=&mut cancel=>return Ok(None),
                    data=worker.fetch_bytes(&a,true)=>data?,
                };
                worker.progress(&a, DownloadState::Saving);
                let path = worker
                    .media
                    .save_media_file(&a.id, a.kind, a.filename.as_deref(), &bytes)
                    .await?;
                Ok::<_, anyhow::Error>(Some(path))
            }
            .await;
            worker.downloads.0.lock().unwrap().remove(&a.id);
            drop(guard);
            if session.has_changed().unwrap_or(true) {
                return;
            }
            match result {
                Ok(Some(path)) => {
                    let id = a.id.clone();
                    let dest = path.clone();
                    if let Err(err) = worker
                        .with_store(move |s| s.update_media_local_path(&id, &dest))
                        .await
                    {
                        tracing::warn!("Failed to cache download path: {err}");
                    }
                    if session.has_changed().unwrap_or(true) {
                        return;
                    }
                    worker.emit(BackendEvent::MediaReady {
                        key,
                        local_path: path.clone(),
                    });
                    worker.progress(&a, DownloadState::Completed(path.clone()));
                    if open_after && !worker.concealed.load(std::sync::atomic::Ordering::Acquire) {
                        if let Err(err) = std::process::Command::new("xdg-open").arg(path).spawn() {
                            worker.emit(BackendEvent::ErrorToast(format!("เปิดไฟล์ไม่ได้ {err}")));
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
            if path.extension().is_none() {
                path.set_extension(ext);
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
            if path.exists() {
                worker.emit(BackendEvent::ErrorToast("ไฟล์นี้มีอยู่แล้ว โปรดเลือกชื่อใหม่".into()));
                return;
            }
            let db = worker.db_path.clone();
            let result = tokio::task::spawn_blocking(move || {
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
        // Only use the attachment cache or original LINE payload; never trust a path from the UI.
        let cached = match self
            .media
            .existing_media_file_path(&a.id, a.kind, a.filename.as_deref())
        {
            Some(path) => path,
            None => {
                let bytes = self.fetch_bytes(&a, false).await?;
                self.media
                    .save_media_file(&a.id, a.kind, a.filename.as_deref(), &bytes)
                    .await?
            }
        };
        if a.kind == MediaKind::Image {
            let mut sent = self.backend.send_image(mid, &cached).await?;
            if let MessageContent::Image { local_path, .. } = &mut sent.content {
                *local_path = Some(cached);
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
                .and_then(crate::media::sanitize_filename)
                .unwrap_or_else(|| "file.bin".into()),
        };
        let path = dir.path().join(filename);
        tokio::fs::copy(&cached, &path).await?;
        let mut sent = self.backend.send_file(mid, &path).await?;
        if let MessageContent::File { local_path, .. } = &mut sent.content {
            *local_path = Some(cached);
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
