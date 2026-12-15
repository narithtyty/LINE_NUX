pub mod line_rs_adapter;
pub mod mock_backend;

use std::path::Path;
use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;
use tokio::sync::mpsc;

use crate::domain::{ChatMessage, ChatSummary, StickerPack};

/// Basic identity returned after a successful login or session restoration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoginProfile {
    pub my_mid: String,
    pub display_name: String,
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

    async fn fetch_recent_messages(&self, chat_mid: &str, limit: usize)
        -> Result<Vec<ChatMessage>>;

    async fn send_text(&self, chat_mid: &str, text: &str) -> Result<ChatMessage>;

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

    async fn start_listening(&self, event_tx: mpsc::UnboundedSender<ChatMessage>) -> Result<()>;

    async fn logout(&self) -> Result<()>;
}
