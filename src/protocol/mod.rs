pub mod line_rs_adapter;
pub mod mock_backend;

use std::path::Path;
use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;
use tokio::sync::mpsc;

use crate::domain::{
    ChatAnnouncement, ChatMessage, ChatSummary, ChatType, ConnectionState, ReactionKind,
    ReadReceipt, StickerPack, TextMentionSpan,
};

/// Basic identity returned after a successful login or session restoration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoginProfile {
    pub my_mid: String,
    pub display_name: String,
}

/// Result of a chat list synchronization including per-source success flags so the bridge
/// avoids overwriting local metadata when a partial upstream RPC fails.
#[derive(Debug, Clone)]
pub struct ChatSyncReport {
    pub chats: Vec<ChatSummary>,
    pub friends_ok: bool,
    pub groups_ok: bool,
    pub boxes_ok: bool,
}

/// Real-time protocol event pushed from the backend listener stream to the bridge worker.
#[derive(Debug, Clone)]
pub enum ProtocolEvent {
    Message(ChatMessage),
    ReadReceipt(ReadReceipt),
    ChatChecked {
        chat_mid: String,
        message_id: String,
    },
    MessageUnsent {
        chat_mid: String,
        message_id: String,
    },
    MessageReaction {
        chat_mid: Option<String>,
        message_id: String,
        reactor_mid: String,
        reaction: Option<ReactionKind>,
    },
    ConnectionState(ConnectionState),
    SyncRequired,
}

/// Abstract protocol backend decoupling the UI/bridge from the concrete LINE SDK.
#[async_trait]
pub trait LineBackend: Send + Sync {
    async fn restore_session(&self) -> Result<Option<LoginProfile>>;

    async fn login_with_qr(
        &self,
        on_qr: Arc<dyn Fn(String) + Send + Sync>,
        on_pin: Arc<dyn Fn(String) + Send + Sync>,
    ) -> Result<LoginProfile>;

    async fn fetch_chats(&self) -> Result<Vec<ChatSummary>>;

    async fn fetch_chats_with_status(&self) -> Result<ChatSyncReport> {
        Ok(ChatSyncReport {
            chats: self.fetch_chats().await?,
            friends_ok: true,
            groups_ok: true,
            boxes_ok: true,
        })
    }

    async fn fetch_recent_messages(&self, chat_mid: &str, limit: usize)
        -> Result<Vec<ChatMessage>>;

    async fn send_text(
        &self,
        chat_mid: &str,
        text: &str,
        reply_to_message_id: Option<&str>,
    ) -> Result<ChatMessage>;

    /// Send a text message with optional `@mention` metadata.
    /// Backends that do not support mentions fall back to plain text.
    async fn send_text_with_mentions(
        &self,
        chat_mid: &str,
        text: &str,
        reply_to_message_id: Option<&str>,
        mentions: &[TextMentionSpan],
    ) -> Result<ChatMessage> {
        let _ = mentions;
        self.send_text(chat_mid, text, reply_to_message_id).await
    }

    async fn send_image(&self, chat_mid: &str, file_path: &Path) -> Result<ChatMessage>;

    async fn send_file(&self, chat_mid: &str, file_path: &Path) -> Result<ChatMessage>;

    async fn send_sticker(
        &self,
        chat_mid: &str,
        package_id: &str,
        sticker_id: &str,
        version: &str,
        stkopt: Option<&str>,
    ) -> Result<ChatMessage>;

    async fn fetch_owned_sticker_packs(&self) -> Result<Vec<StickerPack>> {
        Ok(crate::domain::default_sticker_packs())
    }

    async fn download_media(&self, message_id: &str, preview: bool) -> Result<Vec<u8>>;

    async fn download_image(&self, message_id: &str) -> Result<Vec<u8>> {
        self.download_media(message_id, false).await
    }

    async fn export_raw_media_meta(&self, _message_id: &str) -> Option<String> {
        None
    }

    async fn import_raw_media_meta(&self, _message_id: &str, _raw_json: &str) -> Result<()> {
        Ok(())
    }

    async fn evict_raw_media_meta(&self, _message_id: &str) {}

    /// Whether this backend requires persisted raw Thrift metadata to decrypt E2EE media.
    fn requires_raw_media_meta_for_e2ee(&self) -> bool {
        true
    }

    async fn mark_chat_read(&self, _chat_mid: &str, _last_message_id: &str) -> Result<()> {
        Ok(())
    }

    async fn fetch_read_range(&self, _chat_mid: &str) -> Result<Vec<ReadReceipt>> {
        Ok(Vec::new())
    }

    async fn react_message(
        &self,
        _chat_mid: &str,
        _message_id: &str,
        _reaction: Option<ReactionKind>,
    ) -> Result<()> {
        Ok(())
    }

    async fn unsend_message(&self, _chat_mid: &str, _message_id: &str) -> Result<()> {
        Ok(())
    }

    async fn set_chat_muted(
        &self,
        _chat_mid: &str,
        _chat_type: ChatType,
        _muted: bool,
    ) -> Result<()> {
        Ok(())
    }

    async fn set_chat_favorite(
        &self,
        _chat_mid: &str,
        _chat_type: ChatType,
        _favorite: bool,
    ) -> Result<()> {
        Ok(())
    }

    async fn fetch_announcements(&self, _chat_mid: &str) -> Result<Vec<ChatAnnouncement>> {
        Ok(Vec::new())
    }

    async fn announce_message(
        &self,
        _chat_mid: &str,
        _message_id: &str,
        _text: &str,
    ) -> Result<()> {
        Ok(())
    }

    async fn remove_announcement(&self, _chat_mid: &str, _announcement_seq: i64) -> Result<()> {
        Ok(())
    }

    async fn start_listening(&self, event_tx: mpsc::UnboundedSender<ProtocolEvent>) -> Result<()>;

    async fn logout(&self) -> Result<()>;
}
