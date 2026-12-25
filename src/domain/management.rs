use super::{ChatMessage, MediaKind, MessageContent};
use std::path::PathBuf;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MessageFilter {
    pub room: Option<String>,
    pub query: String,
    pub sender: String,
    pub kind: String,
    pub gallery: bool,
    pub from: Option<i64>,
    pub until: Option<i64>,
    pub before: Option<(i64, String)>,
}
pub const PAGE: usize = 48;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportFormat {
    Text,
    Json,
    Html,
}
impl ExportFormat {
    pub fn extension(self) -> &'static str {
        match self {
            Self::Text => "txt",
            Self::Json => "json",
            Self::Html => "html",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Attachment {
    pub id: String,
    pub kind: MediaKind,
    pub filename: Option<String>,
}

impl ChatMessage {
    pub fn attachment(&self) -> Option<Attachment> {
        if self.is_unsent {
            return None;
        }
        let (id, kind, filename) = match &self.content {
            MessageContent::Image { message_id, .. } => (message_id, MediaKind::Image, None),
            MessageContent::Video { message_id, .. } => (message_id, MediaKind::Video, None),
            MessageContent::Audio { message_id, .. } => (message_id, MediaKind::Audio, None),
            MessageContent::File {
                message_id,
                file_name,
                ..
            } => (
                message_id,
                MediaKind::File,
                crate::media::display_file_name(file_name),
            ),
            _ => return None,
        };
        Some(Attachment {
            id: if id.is_empty() {
                self.id.clone()
            } else {
                id.clone()
            },
            kind,
            filename,
        })
    }

    pub fn can_forward(&self) -> bool {
        !self.is_unsent
            && (matches!(&self.content,MessageContent::Text(t) if !t.trim().is_empty())
                || self.attachment().is_some())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DownloadState {
    Queued,
    Downloading,
    Saving,
    Completed(PathBuf),
    Failed(String),
    Cancelled,
}
impl DownloadState {
    pub fn active(&self) -> bool {
        matches!(self, Self::Queued | Self::Downloading | Self::Saving)
    }
}
