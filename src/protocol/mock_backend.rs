use std::collections::HashMap;
use std::io::Cursor;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use async_trait::async_trait;
use image::{ImageFormat, Rgba, RgbaImage};
use tokio::sync::mpsc;

use crate::domain::{
    ChatAnnouncement, ChatMessage, ChatSummary, ChatType, ConnectionState, MessageContent,
    MessageReaction, ReactionKind, ReadReceipt, StickerPack,
};
use crate::protocol::{LineBackend, LoginProfile, ProtocolEvent};

const MOCK_MY_MID: &str = "u_me_mock";
const MOCK_DISPLAY_NAME: &str = "Ubuntu Rust Dev";

struct MockState {
    logged_in: bool,
    next_id: u64,
    chats: Vec<ChatSummary>,
    messages: HashMap<String, Vec<ChatMessage>>,
    read_receipts: HashMap<String, Vec<ReadReceipt>>,
    announcements: HashMap<String, Vec<ChatAnnouncement>>,
    event_tx: Option<mpsc::UnboundedSender<ProtocolEvent>>,
}

/// Offline mock implementation of [`LineBackend`] with Thai/English sample chats,
/// simulated QR+PIN login, generated PNG images, and real-time auto-replies.
pub struct MockLineBackend {
    fast_login: bool,
    #[cfg(test)]
    pub fail_next_text: std::sync::atomic::AtomicBool,
    #[cfg(test)]
    pub pause_downloads: std::sync::atomic::AtomicBool,
    state: Arc<Mutex<MockState>>,
}

impl MockLineBackend {
    /// Create a new mock backend. Pass `fast_login = true` for fast unit/integration tests
    /// (10ms delays) and `false` for interactive `--mock` GUI mode (~800ms delays).
    pub fn new(fast_login: bool) -> Self {
        let base_ts = now_ms().saturating_sub(3_600_000);
        let seed = seed_mock_data(base_ts);
        Self {
            fast_login,
            #[cfg(test)]
            fail_next_text: Default::default(),
            #[cfg(test)]
            pause_downloads: Default::default(),
            state: Arc::new(Mutex::new(MockState {
                logged_in: false,
                next_id: 1000,
                chats: seed.chats,
                messages: seed.messages,
                read_receipts: seed.read_receipts,
                announcements: seed.announcements,
                event_tx: None,
            })),
        }
    }

    /// Inject a synthetic [`ProtocolEvent`] into the active listener stream (useful for tests).
    pub fn emit_protocol_event(&self, event: ProtocolEvent) {
        let tx = {
            let state = self.lock_state();
            state.event_tx.clone()
        };
        if let Some(tx) = tx {
            let _ = tx.send(event);
        }
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, MockState> {
        match self.state.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    fn step_delay(&self) -> Duration {
        if self.fast_login {
            Duration::from_millis(10)
        } else {
            Duration::from_millis(800)
        }
    }

    fn reply_delay(&self) -> Duration {
        if self.fast_login {
            Duration::from_millis(25)
        } else {
            Duration::from_millis(600)
        }
    }

    fn record_outgoing_and_schedule_reply(
        &self,
        chat_mid: &str,
        content: MessageContent,
        reply_to_message_id: Option<String>,
        reply_text: String,
    ) -> ChatMessage {
        let (outgoing, maybe_reply_ctx) = {
            let mut state = self.lock_state();
            state.next_id += 1;
            let id = format!("mock_out_{}", state.next_id);
            let ts = now_ms();
            let is_e2ee = state
                .chats
                .iter()
                .find(|c| c.chat_mid == chat_mid)
                .map(|c| c.is_e2ee_enabled)
                .unwrap_or(true);

            let normalized_content = match content {
                MessageContent::Image { local_path, .. } => MessageContent::Image {
                    message_id: id.clone(),
                    local_path,
                },
                MessageContent::File {
                    file_name,
                    file_size,
                    local_path,
                    ..
                } => MessageContent::File {
                    message_id: id.clone(),
                    file_name,
                    file_size,
                    local_path,
                },
                other => other,
            };

            let msg = ChatMessage {
                id,
                chat_mid: chat_mid.to_string(),
                sender_mid: MOCK_MY_MID.to_string(),
                sender_name: Some(MOCK_DISPLAY_NAME.to_string()),
                is_outgoing: true,
                content: normalized_content,
                created_at: ts,
                is_e2ee,
                reply_to_message_id,
                is_unsent: false,
                reactions: Vec::new(),
            };

            let preview = msg.content.preview_text();
            state
                .messages
                .entry(chat_mid.to_string())
                .or_default()
                .push(msg.clone());
            if let Some(chat) = state.chats.iter_mut().find(|c| c.chat_mid == chat_mid) {
                chat.last_message_preview = preview;
                chat.last_message_at = ts;
            }

            let reply_sender_name = state
                .chats
                .iter()
                .find(|c| c.chat_mid == chat_mid)
                .map(|c| c.name.clone())
                .unwrap_or_else(|| chat_mid.to_string());
            let reply_sender_mid = if chat_mid.starts_with('c') {
                "u_rust_member".to_string()
            } else {
                chat_mid.to_string()
            };

            let ctx = state
                .event_tx
                .clone()
                .map(|tx| (tx, reply_sender_mid, reply_sender_name, is_e2ee));

            (msg, ctx)
        };

        if let Some((tx, sender_mid, sender_name, is_e2ee)) = maybe_reply_ctx {
            let state_arc = Arc::clone(&self.state);
            let chat_mid_owned = chat_mid.to_string();
            let outgoing_id = outgoing.id.clone();
            let delay = self.reply_delay();
            tokio::spawn(async move {
                tokio::time::sleep(delay).await;
                let (receipt, reply_msg) = {
                    let mut state = match state_arc.lock() {
                        Ok(g) => g,
                        Err(p) => p.into_inner(),
                    };
                    if !state.logged_in {
                        return;
                    }
                    state.next_id += 1;
                    let ts = now_ms();
                    let receipt = ReadReceipt {
                        chat_mid: chat_mid_owned.clone(),
                        reader_mid: sender_mid.clone(),
                        last_read_message_id: outgoing_id,
                        read_at: ts,
                    };
                    let list = state
                        .read_receipts
                        .entry(chat_mid_owned.clone())
                        .or_default();
                    if let Some(existing) = list
                        .iter_mut()
                        .find(|r| r.reader_mid == receipt.reader_mid)
                    {
                        *existing = receipt.clone();
                    } else {
                        list.push(receipt.clone());
                    }

                    let reply = ChatMessage {
                        id: format!("mock_reply_{}", state.next_id),
                        chat_mid: chat_mid_owned.clone(),
                        sender_mid,
                        sender_name: Some(sender_name),
                        is_outgoing: false,
                        content: MessageContent::Text(reply_text),
                        created_at: ts,
                        is_e2ee,
                        reply_to_message_id: None,
                        is_unsent: false,
                        reactions: Vec::new(),
                    };
                    let preview = reply.content.preview_text();
                    state
                        .messages
                        .entry(chat_mid_owned.clone())
                        .or_default()
                        .push(reply.clone());
                    if let Some(chat) = state
                        .chats
                        .iter_mut()
                        .find(|c| c.chat_mid == chat_mid_owned)
                    {
                        chat.last_message_preview = preview;
                        chat.last_message_at = ts;
                    }
                    (receipt, reply)
                };
                let _ = tx.send(ProtocolEvent::ReadReceipt(receipt));
                let _ = tx.send(ProtocolEvent::Message(reply_msg));
            });
        }

        outgoing
    }
}

#[async_trait]
impl LineBackend for MockLineBackend {
    fn requires_raw_media_meta_for_e2ee(&self) -> bool {
        false
    }

    async fn restore_session(&self) -> Result<Option<LoginProfile>> {
        let state = self.lock_state();
        if state.logged_in {
            Ok(Some(LoginProfile {
                my_mid: MOCK_MY_MID.to_string(),
                display_name: MOCK_DISPLAY_NAME.to_string(),
            }))
        } else {
            Ok(None)
        }
    }

    async fn login_with_qr(
        &self,
        on_qr: Arc<dyn Fn(String) + Send + Sync>,
        on_pin: Arc<dyn Fn(String) + Send + Sync>,
    ) -> Result<LoginProfile> {
        let delay = self.step_delay();
        on_qr("https://line.me/R/au/q/LINE-NUX-UBUNTU-MOCK-QR".to_string());
        tokio::time::sleep(delay).await;

        on_pin("482910".to_string());
        tokio::time::sleep(delay).await;

        {
            let mut state = self.lock_state();
            state.logged_in = true;
        }

        Ok(LoginProfile {
            my_mid: MOCK_MY_MID.to_string(),
            display_name: MOCK_DISPLAY_NAME.to_string(),
        })
    }

    async fn fetch_chats(&self) -> Result<Vec<ChatSummary>> {
        let state = self.lock_state();
        let mut chats = state.chats.clone();
        chats.sort_by(|a, b| {
            b.is_favorite
                .cmp(&a.is_favorite)
                .then_with(|| b.last_message_at.cmp(&a.last_message_at))
        });
        Ok(chats)
    }

    async fn fetch_recent_messages(
        &self,
        chat_mid: &str,
        limit: usize,
    ) -> Result<Vec<ChatMessage>> {
        let state = self.lock_state();
        let Some(msgs) = state.messages.get(chat_mid) else {
            return Ok(Vec::new());
        };
        let mut sorted = msgs.clone();
        sorted.sort_by(|a, b| a.created_at.cmp(&b.created_at).then_with(|| a.id.cmp(&b.id)));
        let start = sorted.len().saturating_sub(limit);
        Ok(sorted[start..].to_vec())
    }

    async fn send_text(
        &self,
        chat_mid: &str,
        text: &str,
        reply_to_message_id: Option<&str>,
    ) -> Result<ChatMessage> {
        #[cfg(test)]
        if self
            .fail_next_text
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            anyhow::bail!("simulated delivery failure");
        }
        let reply_text = if chat_mid == "u_alice" {
            format!("Got it! Re: \"{text}\" 👍")
        } else {
            format!("รับทราบครับ: \"{text}\" ✨")
        };
        let reply_id = reply_to_message_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        Ok(self.record_outgoing_and_schedule_reply(
            chat_mid,
            MessageContent::Text(text.to_string()),
            reply_id,
            reply_text,
        ))
    }

    async fn send_image(&self, chat_mid: &str, file_path: &Path) -> Result<ChatMessage> {
        let reply_text = if chat_mid == "u_alice" {
            "Nice photo! Received clearly on Ubuntu.".to_string()
        } else {
            "ได้รับรูปภาพเรียบร้อยแล้วครับ 📷".to_string()
        };
        Ok(self.record_outgoing_and_schedule_reply(
            chat_mid,
            MessageContent::Image {
                message_id: String::new(),
                local_path: Some(file_path.to_path_buf()),
            },
            None,
            reply_text,
        ))
    }

    async fn send_file(&self, chat_mid: &str, file_path: &Path) -> Result<ChatMessage> {
        let file_name = file_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "file".to_string());
        let file_size = tokio::fs::metadata(file_path)
            .await
            .map(|m| m.len())
            .unwrap_or(0);
        let reply_text = if chat_mid == "u_alice" {
            format!("Received file \"{file_name}\"!")
        } else {
            format!("ได้รับไฟล์ \"{file_name}\" เรียบร้อยแล้วครับ 📎")
        };
        Ok(self.record_outgoing_and_schedule_reply(
            chat_mid,
            MessageContent::File {
                message_id: String::new(),
                file_name,
                file_size,
                local_path: Some(file_path.to_path_buf()),
            },
            None,
            reply_text,
        ))
    }

    async fn send_sticker(
        &self,
        chat_mid: &str,
        package_id: &str,
        sticker_id: &str,
        _version: &str,
        _stkopt: Option<&str>,
    ) -> Result<ChatMessage> {
        let reply_text = if chat_mid == "u_alice" {
            format!("Cute sticker (#{sticker_id})!")
        } else {
            format!("สติกเกอร์น่ารักมากครับ (#{sticker_id}) 😊")
        };
        Ok(self.record_outgoing_and_schedule_reply(
            chat_mid,
            MessageContent::Sticker {
                package_id: package_id.to_string(),
                sticker_id: sticker_id.to_string(),
                local_path: None,
            },
            None,
            reply_text,
        ))
    }

    async fn fetch_owned_sticker_packs(&self) -> Result<Vec<StickerPack>> {
        Ok(crate::domain::default_sticker_packs())
    }

    async fn download_media(&self, message_id: &str, preview: bool) -> Result<Vec<u8>> {
        #[cfg(test)]
        if self.pause_downloads.load(std::sync::atomic::Ordering::SeqCst){
            std::future::pending::<()>().await;
        }
        if preview || message_id.starts_with("mock_img") || message_id.starts_with("mock_out") {
            return generate_mock_png();
        }
        if message_id.contains("file") {
            return Ok(format!(
                "LINE_NUX Mock Attachment ({message_id})\nGenerated locally for offline testing.\n"
            )
            .into_bytes());
        }
        if message_id.contains("audio") {
            return Ok(b"MOCK-M4A-AUDIO-STREAM-LINE-NUX".to_vec());
        }
        if message_id.contains("video") {
            return Ok(b"MOCK-MP4-VIDEO-STREAM-LINE-NUX".to_vec());
        }
        generate_mock_png()
    }

    async fn mark_chat_read(&self, chat_mid: &str, _last_message_id: &str) -> Result<()> {
        let mut state = self.lock_state();
        if let Some(chat) = state.chats.iter_mut().find(|c| c.chat_mid == chat_mid) {
            chat.unread_count = 0;
        }
        Ok(())
    }

    async fn fetch_read_range(&self, chat_mid: &str) -> Result<Vec<ReadReceipt>> {
        let state = self.lock_state();
        Ok(state
            .read_receipts
            .get(chat_mid)
            .cloned()
            .unwrap_or_default())
    }

    async fn react_message(
        &self,
        chat_mid: &str,
        message_id: &str,
        reaction: Option<ReactionKind>,
    ) -> Result<()> {
        let tx = {
            let mut state = self.lock_state();
            if let Some(msgs) = state.messages.get_mut(chat_mid) {
                if let Some(msg) = msgs.iter_mut().find(|m| m.id == message_id) {
                    msg.reactions.retain(|r| r.reactor_mid != MOCK_MY_MID);
                    if let Some(kind) = reaction {
                        msg.reactions.push(MessageReaction {
                            reactor_mid: MOCK_MY_MID.to_string(),
                            kind,
                        });
                    }
                }
            }
            state.event_tx.clone()
        };
        if let Some(tx) = tx {
            let _ = tx.send(ProtocolEvent::MessageReaction {
                chat_mid: Some(chat_mid.to_string()),
                message_id: message_id.to_string(),
                reactor_mid: MOCK_MY_MID.to_string(),
                reaction,
            });
        }
        Ok(())
    }

    async fn unsend_message(&self, chat_mid: &str, message_id: &str) -> Result<()> {
        let tx = {
            let mut state = self.lock_state();
            let mut was_latest = false;
            if let Some(msgs) = state.messages.get_mut(chat_mid) {
                if let Some(idx) = msgs.iter().position(|m| m.id == message_id) {
                    msgs[idx].is_unsent = true;
                    msgs[idx].reactions.clear();
                    was_latest = idx + 1 == msgs.len();
                }
            }
            if was_latest {
                if let Some(chat) = state.chats.iter_mut().find(|c| c.chat_mid == chat_mid) {
                    chat.last_message_preview = "ยกเลิกข้อความแล้ว".to_string();
                }
            }
            state.event_tx.clone()
        };
        if let Some(tx) = tx {
            let _ = tx.send(ProtocolEvent::MessageUnsent {
                chat_mid: chat_mid.to_string(),
                message_id: message_id.to_string(),
            });
        }
        Ok(())
    }

    async fn set_chat_muted(
        &self,
        chat_mid: &str,
        _chat_type: ChatType,
        muted: bool,
    ) -> Result<()> {
        let mut state = self.lock_state();
        if let Some(chat) = state.chats.iter_mut().find(|c| c.chat_mid == chat_mid) {
            chat.is_muted = muted;
        }
        Ok(())
    }

    async fn set_chat_favorite(
        &self,
        chat_mid: &str,
        _chat_type: ChatType,
        favorite: bool,
    ) -> Result<()> {
        let mut state = self.lock_state();
        if let Some(chat) = state.chats.iter_mut().find(|c| c.chat_mid == chat_mid) {
            chat.is_favorite = favorite;
        }
        Ok(())
    }

    async fn fetch_announcements(&self, chat_mid: &str) -> Result<Vec<ChatAnnouncement>> {
        let state = self.lock_state();
        Ok(state
            .announcements
            .get(chat_mid)
            .cloned()
            .unwrap_or_default())
    }

    async fn announce_message(&self, chat_mid: &str, message_id: &str, text: &str) -> Result<()> {
        let mut state = self.lock_state();
        state.next_id += 1;
        let seq = state.next_id as i64;
        let ann = ChatAnnouncement {
            seq,
            chat_mid: chat_mid.to_string(),
            message_id: Some(message_id.to_string()),
            text: text.to_string(),
            creator_mid: Some(MOCK_MY_MID.to_string()),
            created_at: now_ms(),
        };
        let list = state
            .announcements
            .entry(chat_mid.to_string())
            .or_default();
        list.insert(0, ann);
        Ok(())
    }

    async fn remove_announcement(&self, chat_mid: &str, announcement_seq: i64) -> Result<()> {
        let mut state = self.lock_state();
        if let Some(list) = state.announcements.get_mut(chat_mid) {
            list.retain(|a| a.seq != announcement_seq);
        }
        Ok(())
    }

    async fn start_listening(&self, event_tx: mpsc::UnboundedSender<ProtocolEvent>) -> Result<()> {
        let _ = event_tx.send(ProtocolEvent::ConnectionState(ConnectionState::Connected));
        let mut state = self.lock_state();
        state.event_tx = Some(event_tx);
        Ok(())
    }

    async fn logout(&self) -> Result<()> {
        let mut state = self.lock_state();
        state.logged_in = false;
        state.event_tx = None;
        Ok(())
    }
}

fn generate_mock_png() -> Result<Vec<u8>> {
    let width = 240u32;
    let height = 160u32;
    let mut img = RgbaImage::new(width, height);

    for y in 0..height {
        for x in 0..width {
            let is_border = x < 8 || x >= width - 8 || y < 8 || y >= height - 8;
            if is_border {
                img.put_pixel(x, y, Rgba([255, 255, 255, 255]));
            } else {
                // LINE green gradient (#06C755 -> #039A40) with subtle diagonal highlight.
                let t = (x as f32 / width as f32) * 0.5 + (y as f32 / height as f32) * 0.5;
                let r = (6.0 + (18.0 - 6.0) * (1.0 - t)) as u8;
                let g = (199.0 - (199.0 - 148.0) * t) as u8;
                let b = (85.0 - (85.0 - 58.0) * t) as u8;
                img.put_pixel(x, y, Rgba([r, g, b, 255]));
            }
        }
    }

    let mut buf = Vec::new();
    img.write_to(&mut Cursor::new(&mut buf), ImageFormat::Png)
        .context("failed to encode mock PNG image")?;
    Ok(buf)
}

struct MockSeedData {
    chats: Vec<ChatSummary>,
    messages: HashMap<String, Vec<ChatMessage>>,
    read_receipts: HashMap<String, Vec<ReadReceipt>>,
    announcements: HashMap<String, Vec<ChatAnnouncement>>,
}

fn seed_mock_data(base_ts: i64) -> MockSeedData {
    let mint_msgs = vec![
        ChatMessage {
            id: "mock_mint_1".to_string(),
            chat_mid: "u_mint".to_string(),
            sender_mid: "u_mint".to_string(),
            sender_name: Some("น้องมิ้นท์".to_string()),
            is_outgoing: false,
            content: MessageContent::Text("สวัสดีครับ 🎉 ไปกินกาแฟกันไหม ☕️".to_string()),
            created_at: base_ts + 10_000,
            is_e2ee: true,
            reply_to_message_id: None,
            is_unsent: false,
            reactions: vec![MessageReaction {
                reactor_mid: MOCK_MY_MID.to_string(),
                kind: ReactionKind::Love,
            }],
        },
        ChatMessage {
            id: "mock_mint_2".to_string(),
            chat_mid: "u_mint".to_string(),
            sender_mid: MOCK_MY_MID.to_string(),
            sender_name: Some(MOCK_DISPLAY_NAME.to_string()),
            is_outgoing: true,
            content: MessageContent::Text("ไปสิครับ เดี๋ยวส่งรูปร้านให้ดูนะ".to_string()),
            created_at: base_ts + 20_000,
            is_e2ee: true,
            reply_to_message_id: Some("mock_mint_1".to_string()),
            is_unsent: false,
            reactions: Vec::new(),
        },
        ChatMessage {
            id: "mock_mint_emoji".to_string(),
            chat_mid: "u_mint".to_string(),
            sender_mid: "u_mint".to_string(),
            sender_name: Some("น้องมิ้นท์".to_string()),
            is_outgoing: false,
            content: MessageContent::Text("🫶🔥".to_string()),
            created_at: base_ts + 25_000,
            is_e2ee: true,
            reply_to_message_id: None,
            is_unsent: false,
            reactions: Vec::new(),
        },
        ChatMessage {
            id: "mock_img_1".to_string(),
            chat_mid: "u_mint".to_string(),
            sender_mid: "u_mint".to_string(),
            sender_name: Some("น้องมิ้นท์".to_string()),
            is_outgoing: false,
            content: MessageContent::Image {
                message_id: "mock_img_1".to_string(),
                local_path: None,
            },
            created_at: base_ts + 30_000,
            is_e2ee: true,
            reply_to_message_id: None,
            is_unsent: false,
            reactions: Vec::new(),
        },
        ChatMessage {
            id: "mock_mint_4".to_string(),
            chat_mid: "u_mint".to_string(),
            sender_mid: "u_mint".to_string(),
            sender_name: Some("น้องมิ้นท์".to_string()),
            is_outgoing: false,
            content: MessageContent::Sticker {
                package_id: "446".to_string(),
                sticker_id: "1988".to_string(),
                local_path: None,
            },
            created_at: base_ts + 40_000,
            is_e2ee: true,
            reply_to_message_id: None,
            is_unsent: false,
            reactions: Vec::new(),
        },
        ChatMessage {
            id: "mock_loc_1".to_string(),
            chat_mid: "u_mint".to_string(),
            sender_mid: "u_mint".to_string(),
            sender_name: Some("น้องมิ้นท์".to_string()),
            is_outgoing: false,
            content: MessageContent::Location {
                title: "สยามพารากอน (Siam Paragon)".to_string(),
                address: "991 ถนนพระรามที่ 1 แขวงปทุมวัน เขตปทุมวัน กรุงเทพมหานคร 10330"
                    .to_string(),
                latitude: 13.74663,
                longitude: 100.53474,
            },
            created_at: base_ts + 42_000,
            is_e2ee: true,
            reply_to_message_id: None,
            is_unsent: false,
            reactions: Vec::new(),
        },
        ChatMessage {
            id: "mock_audio_1".to_string(),
            chat_mid: "u_mint".to_string(),
            sender_mid: "u_mint".to_string(),
            sender_name: Some("น้องมิ้นท์".to_string()),
            is_outgoing: false,
            content: MessageContent::Audio {
                message_id: "mock_audio_1".to_string(),
                duration_ms: Some(12_000),
                local_path: None,
            },
            created_at: base_ts + 44_000,
            is_e2ee: true,
            reply_to_message_id: None,
            is_unsent: false,
            reactions: Vec::new(),
        },
        ChatMessage {
            id: "mock_video_1".to_string(),
            chat_mid: "u_mint".to_string(),
            sender_mid: "u_mint".to_string(),
            sender_name: Some("น้องมิ้นท์".to_string()),
            is_outgoing: false,
            content: MessageContent::Video {
                message_id: "mock_video_1".to_string(),
                duration_ms: Some(45_000),
                preview_local_path: None,
                local_path: None,
            },
            created_at: base_ts + 46_000,
            is_e2ee: true,
            reply_to_message_id: None,
            is_unsent: false,
            reactions: Vec::new(),
        },
        ChatMessage {
            id: "mock_flex_bank".to_string(),
            chat_mid: "u_mint".to_string(),
            sender_mid: "u_mint".to_string(),
            sender_name: Some("น้องมิ้นท์".to_string()),
            is_outgoing: false,
            content: MessageContent::Flex {
                alt_text: "แจ้งเตือนโอนเงินสำเร็จ 1,250.00 บาท".to_string(),
                flex_json: r##"{
                    "type": "bubble",
                    "header": {
                        "type": "box",
                        "layout": "vertical",
                        "backgroundColor": "#059669",
                        "paddingAll": "12px",
                        "contents": [
                            { "type": "text", "text": "โอนเงินสำเร็จ", "weight": "bold", "size": "md", "color": "#FFFFFF" }
                        ]
                    },
                    "body": {
                        "type": "box",
                        "layout": "vertical",
                        "spacing": "sm",
                        "contents": [
                            { "type": "text", "text": "ยอดเงินโอน", "size": "xs", "color": "#64748B" },
                            { "type": "text", "text": "1,250.00 บาท", "weight": "bold", "size": "xl", "color": "#059669" },
                            { "type": "separator" },
                            { "type": "text", "text": "ผู้รับ: น้องมิ้นท์ คาเฟ่", "size": "sm", "wrap": true },
                            { "type": "text", "text": "รหัสอ้างอิง: TXN-20261214-8842", "size": "xs", "color": "#64748B" }
                        ]
                    },
                    "footer": {
                        "type": "box",
                        "layout": "vertical",
                        "contents": [
                            {
                                "type": "button",
                                "style": "primary",
                                "color": "#2563EB",
                                "action": {
                                    "type": "uri",
                                    "label": "ดูรายละเอียดรายการ",
                                    "uri": "https://line.me"
                                }
                            }
                        ]
                    }
                }"##.to_string(),
            },
            created_at: base_ts + 48_000,
            is_e2ee: true,
            reply_to_message_id: None,
            is_unsent: false,
            reactions: Vec::new(),
        },
        ChatMessage {
            id: "mock_call_audio_1".to_string(),
            chat_mid: "u_mint".to_string(),
            sender_mid: MOCK_MY_MID.to_string(),
            sender_name: Some(MOCK_DISPLAY_NAME.to_string()),
            is_outgoing: true,
            content: MessageContent::Call {
                is_video: false,
                is_group: false,
                status: "NORMAL".to_string(),
                duration_ms: Some(65_000),
            },
            created_at: base_ts + 49_000,
            is_e2ee: true,
            reply_to_message_id: None,
            is_unsent: false,
            reactions: Vec::new(),
        },
        ChatMessage {
            id: "mock_call_missed_1".to_string(),
            chat_mid: "u_mint".to_string(),
            sender_mid: "u_mint".to_string(),
            sender_name: Some("น้องมิ้นท์".to_string()),
            is_outgoing: false,
            content: MessageContent::Call {
                is_video: true,
                is_group: false,
                status: "NO_ANSWER".to_string(),
                duration_ms: None,
            },
            created_at: base_ts + 50_000,
            is_e2ee: true,
            reply_to_message_id: None,
            is_unsent: false,
            reactions: Vec::new(),
        },
        ChatMessage {
            id: "mock_contact_1".to_string(),
            chat_mid: "u_mint".to_string(),
            sender_mid: "u_mint".to_string(),
            sender_name: Some("น้องมิ้นท์".to_string()),
            is_outgoing: false,
            content: MessageContent::Contact {
                mid: "u_somchai".to_string(),
                display_name: "สมชาย Dev".to_string(),
            },
            created_at: base_ts + 51_000,
            is_e2ee: true,
            reply_to_message_id: None,
            is_unsent: false,
            reactions: Vec::new(),
        },
    ];

    let rust_msgs = vec![
        ChatMessage {
            id: "mock_rust_event_1".to_string(),
            chat_mid: "c_rust_th".to_string(),
            sender_mid: "u_somchai".to_string(),
            sender_name: Some("สมชาย Dev".to_string()),
            is_outgoing: false,
            content: MessageContent::ChatEvent {
                summary: "สมชาย Dev เชิญ นีน่า เข้ากลุ่ม".to_string(),
            },
            created_at: base_ts + 12_000,
            is_e2ee: false,
            reply_to_message_id: None,
            is_unsent: false,
            reactions: Vec::new(),
        },
        ChatMessage {
            id: "mock_rust_1".to_string(),
            chat_mid: "c_rust_th".to_string(),
            sender_mid: "u_somchai".to_string(),
            sender_name: Some("สมชาย Dev".to_string()),
            is_outgoing: false,
            content: MessageContent::Text(
                "ยินดีต้อนรับสู่กลุ่ม Rust Thailand 🦀 ทดสอบ LINE_NUX บน Ubuntu กัน!".to_string(),
            ),
            created_at: base_ts + 15_000,
            is_e2ee: false,
            reply_to_message_id: None,
            is_unsent: false,
            reactions: Vec::new(),
        },
        ChatMessage {
            id: "mock_rust_2".to_string(),
            chat_mid: "c_rust_th".to_string(),
            sender_mid: "u_nina".to_string(),
            sender_name: Some("นีน่า".to_string()),
            is_outgoing: false,
            content: MessageContent::Text(
                "Rust + egui บน Ubuntu ลื่นมาก 🦀🔥🇹🇭".to_string(),
            ),
            created_at: base_ts + 35_000,
            is_e2ee: false,
            reply_to_message_id: Some("mock_rust_1".to_string()),
            is_unsent: false,
            reactions: vec![
                MessageReaction {
                    reactor_mid: "u_somchai".to_string(),
                    kind: ReactionKind::Nice,
                },
                MessageReaction {
                    reactor_mid: "u_nina".to_string(),
                    kind: ReactionKind::Love,
                },
            ],
        },
        ChatMessage {
            id: "mock_file_1".to_string(),
            chat_mid: "c_rust_th".to_string(),
            sender_mid: "u_somchai".to_string(),
            sender_name: Some("สมชาย Dev".to_string()),
            is_outgoing: false,
            content: MessageContent::File {
                message_id: "mock_file_1".to_string(),
                file_name: "LINE_NUX_Guide.pdf".to_string(),
                file_size: 1_450_000,
                local_path: None,
            },
            created_at: base_ts + 37_000,
            is_e2ee: false,
            reply_to_message_id: None,
            is_unsent: false,
            reactions: Vec::new(),
        },
        ChatMessage {
            id: "mock_rust_event_2".to_string(),
            chat_mid: "c_rust_th".to_string(),
            sender_mid: "u_somchai".to_string(),
            sender_name: Some("สมชาย Dev".to_string()),
            is_outgoing: false,
            content: MessageContent::ChatEvent {
                summary: "สมชาย Dev ปักหมุดข้อความ".to_string(),
            },
            created_at: base_ts + 39_000,
            is_e2ee: false,
            reply_to_message_id: None,
            is_unsent: false,
            reactions: Vec::new(),
        },
    ];

    let alice_msgs = vec![
        ChatMessage {
            id: "mock_alice_1".to_string(),
            chat_mid: "u_alice".to_string(),
            sender_mid: "u_alice".to_string(),
            sender_name: Some("Alice Ubuntu".to_string()),
            is_outgoing: false,
            content: MessageContent::Text(
                "Hey! How is the native Rust LINE client coming along on Ubuntu?".to_string(),
            ),
            created_at: base_ts + 25_000,
            is_e2ee: true,
            reply_to_message_id: None,
            is_unsent: false,
            reactions: Vec::new(),
        },
        ChatMessage {
            id: "mock_alice_2".to_string(),
            chat_mid: "u_alice".to_string(),
            sender_mid: MOCK_MY_MID.to_string(),
            sender_name: Some(MOCK_DISPLAY_NAME.to_string()),
            is_outgoing: true,
            content: MessageContent::Text(
                "E2EE, local SQLite caching, and instant repaint bridge are ready!".to_string(),
            ),
            created_at: base_ts + 32_000,
            is_e2ee: true,
            reply_to_message_id: None,
            is_unsent: false,
            reactions: Vec::new(),
        },
    ];

    let chats = vec![
        ChatSummary {
            chat_mid: "u_mint".to_string(),
            name: "น้องมิ้นท์ (E2EE)".to_string(),
            chat_type: ChatType::User,
            avatar_url: None,
            avatar_local_path: None,
            last_message_preview: "[รายชื่อ] สมชาย Dev".to_string(),
            last_message_at: base_ts + 51_000,
            unread_count: 2,
            is_e2ee_enabled: true,
            is_muted: false,
            is_favorite: true,
        },
        ChatSummary {
            chat_mid: "c_rust_th".to_string(),
            name: "กลุ่ม Rust Thailand 🦀".to_string(),
            chat_type: ChatType::Group,
            avatar_url: None,
            avatar_local_path: None,
            last_message_preview: "สมชาย Dev ปักหมุดข้อความ".to_string(),
            last_message_at: base_ts + 39_000,
            unread_count: 1,
            is_e2ee_enabled: false,
            is_muted: false,
            is_favorite: false,
        },
        ChatSummary {
            chat_mid: "u_alice".to_string(),
            name: "Alice Ubuntu".to_string(),
            chat_type: ChatType::User,
            avatar_url: None,
            avatar_local_path: None,
            last_message_preview: "E2EE, local SQLite caching, and instant repaint bridge are ready!"
                .to_string(),
            last_message_at: base_ts + 32_000,
            unread_count: 0,
            is_e2ee_enabled: true,
            is_muted: false,
            is_favorite: false,
        },
    ];

    let mut messages = HashMap::new();
    messages.insert("u_mint".to_string(), mint_msgs);
    messages.insert("c_rust_th".to_string(), rust_msgs);
    messages.insert("u_alice".to_string(), alice_msgs);

    let mut read_receipts = HashMap::new();
    read_receipts.insert(
        "u_mint".to_string(),
        vec![ReadReceipt {
            chat_mid: "u_mint".to_string(),
            reader_mid: "u_mint".to_string(),
            last_read_message_id: "mock_call_audio_1".to_string(),
            read_at: base_ts + 49_500,
        }],
    );
    read_receipts.insert(
        "c_rust_th".to_string(),
        vec![
            ReadReceipt {
                chat_mid: "c_rust_th".to_string(),
                reader_mid: "u_somchai".to_string(),
                last_read_message_id: "mock_rust_event_2".to_string(),
                read_at: base_ts + 39_500,
            },
            ReadReceipt {
                chat_mid: "c_rust_th".to_string(),
                reader_mid: "u_nina".to_string(),
                last_read_message_id: "mock_rust_2".to_string(),
                read_at: base_ts + 36_000,
            },
        ],
    );
    read_receipts.insert(
        "u_alice".to_string(),
        vec![ReadReceipt {
            chat_mid: "u_alice".to_string(),
            reader_mid: "u_alice".to_string(),
            last_read_message_id: "mock_alice_2".to_string(),
            read_at: base_ts + 33_000,
        }],
    );

    let mut announcements = HashMap::new();
    announcements.insert(
        "c_rust_th".to_string(),
        vec![ChatAnnouncement {
            seq: 1,
            chat_mid: "c_rust_th".to_string(),
            message_id: Some("mock_rust_1".to_string()),
            text: "ยินดีต้อนรับสู่กลุ่ม Rust Thailand 🦀 ทดสอบ LINE_NUX บน Ubuntu กัน!".to_string(),
            creator_mid: Some("u_somchai".to_string()),
            created_at: base_ts + 39_000,
        }],
    );

    MockSeedData {
        chats,
        messages,
        read_receipts,
        announcements,
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn mock_backend_qr_login_and_download_image() -> Result<()> {
        let backend = MockLineBackend::new(true);
        assert!(backend.restore_session().await?.is_none());

        let qr_seen = Arc::new(Mutex::new(None::<String>));
        let pin_seen = Arc::new(Mutex::new(None::<String>));
        let qr_clone = Arc::clone(&qr_seen);
        let pin_clone = Arc::clone(&pin_seen);

        let profile = backend
            .login_with_qr(
                Arc::new(move |url| {
                    if let Ok(mut g) = qr_clone.lock() {
                        *g = Some(url);
                    }
                }),
                Arc::new(move |pin| {
                    if let Ok(mut g) = pin_clone.lock() {
                        *g = Some(pin);
                    }
                }),
            )
            .await?;

        assert_eq!(profile.my_mid, MOCK_MY_MID);
        assert_eq!(profile.display_name, MOCK_DISPLAY_NAME);
        assert_eq!(
            qr_seen.lock().ok().and_then(|g| g.clone()).as_deref(),
            Some("https://line.me/R/au/q/LINE-NUX-UBUNTU-MOCK-QR")
        );
        assert_eq!(
            pin_seen.lock().ok().and_then(|g| g.clone()).as_deref(),
            Some("482910")
        );

        let chats = backend.fetch_chats().await?;
        assert_eq!(chats.len(), 3);
        assert_eq!(chats[0].chat_mid, "u_mint");

        let png = backend.download_image("mock_img_1").await?;
        assert_eq!(image::guess_format(&png)?, ImageFormat::Png);

        backend.logout().await?;
        assert!(backend.restore_session().await?.is_none());
        Ok(())
    }
}
