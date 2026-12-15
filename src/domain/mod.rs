pub mod flex;

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

pub use flex::extract_flex_plain_text;

/// Type of a LINE conversation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChatType {
    User,
    Group,
    Room,
}

impl ChatType {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Group => "group",
            Self::Room => "room",
        }
    }

    pub fn from_str_lossy(value: &str) -> Self {
        match value.to_ascii_lowercase().as_str() {
            "group" => Self::Group,
            "room" => Self::Room,
            _ => Self::User,
        }
    }
}

/// Summary row shown in the left-hand chat list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatSummary {
    pub chat_mid: String,
    pub name: String,
    pub chat_type: ChatType,
    pub avatar_url: Option<String>,
    pub avatar_local_path: Option<PathBuf>,
    pub last_message_preview: String,
    pub last_message_at: i64,
    pub unread_count: u32,
    pub is_e2ee_enabled: bool,
}

/// Kind of downloadable or cached media attachment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MediaKind {
    Image,
    VideoPreview,
    Video,
    Audio,
    File,
}

/// Domain payload of a chat message.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum MessageContent {
    Text(String),
    Image {
        message_id: String,
        local_path: Option<PathBuf>,
    },
    Sticker {
        package_id: String,
        sticker_id: String,
        local_path: Option<PathBuf>,
    },
    Video {
        message_id: String,
        duration_ms: Option<u64>,
        preview_local_path: Option<PathBuf>,
        local_path: Option<PathBuf>,
    },
    Audio {
        message_id: String,
        duration_ms: Option<u64>,
        local_path: Option<PathBuf>,
    },
    File {
        message_id: String,
        file_name: String,
        file_size: u64,
        local_path: Option<PathBuf>,
    },
    Location {
        title: String,
        address: String,
        latitude: f64,
        longitude: f64,
    },
    Flex {
        alt_text: String,
        flex_json: String,
    },
    Call {
        is_video: bool,
        is_group: bool,
        status: String,
        duration_ms: Option<u64>,
    },
    Contact {
        mid: String,
        display_name: String,
    },
    ChatEvent {
        summary: String,
    },
    Unsupported(String),
}

fn format_call_duration(duration_ms: Option<u64>) -> Option<String> {
    let ms = duration_ms.filter(|&d| d > 0)?;
    let total_secs = ms / 1000;
    let hours = total_secs / 3600;
    let mins = (total_secs % 3600) / 60;
    let secs = total_secs % 60;
    if hours > 0 {
        Some(format!("{hours}:{mins:02}:{secs:02}"))
    } else {
        Some(format!("{mins}:{secs:02}"))
    }
}

/// Format a 1:1 or group call status and optional duration into a natural Thai label.
pub fn format_call_label(
    is_video: bool,
    is_group: bool,
    status: &str,
    duration_ms: Option<u64>,
) -> String {
    let dur = format_call_duration(duration_ms);
    let normalized = status.trim().to_ascii_uppercase();

    if is_group {
        match normalized.as_str() {
            "GROUP_STARTED" => {
                if is_video {
                    "เริ่มวิดีโอคอลกลุ่ม".to_string()
                } else {
                    "เริ่มโทรกลุ่ม".to_string()
                }
            }
            "GROUP_ENDED" => {
                let base = if is_video {
                    "สิ้นสุดวิดีโอคอลกลุ่ม"
                } else {
                    "สิ้นสุดโทรกลุ่ม"
                };
                match dur {
                    Some(d) => format!("{base} • {d}"),
                    None => base.to_string(),
                }
            }
            _ => {
                let base = if is_video {
                    "วิดีโอคอลกลุ่ม"
                } else {
                    "โทรกลุ่ม"
                };
                match dur {
                    Some(d) => format!("{base} • {d}"),
                    None => base.to_string(),
                }
            }
        }
    } else {
        match normalized.as_str() {
            "NO_ANSWER" => {
                if is_video {
                    "ไม่ได้รับวิดีโอคอล".to_string()
                } else {
                    "สายที่ไม่ได้รับ".to_string()
                }
            }
            "CANCELED" => {
                if is_video {
                    "ยกเลิกวิดีโอคอล".to_string()
                } else {
                    "ยกเลิกการโทร".to_string()
                }
            }
            "REJECTED" | "BUSY" => "สายไม่ว่าง / ปฏิเสธสาย".to_string(),
            _ => {
                let base = if is_video {
                    "วิดีโอคอล"
                } else {
                    "โทรเสียง"
                };
                match dur {
                    Some(d) => format!("{base} • {d}"),
                    None => base.to_string(),
                }
            }
        }
    }
}

impl MessageContent {
    pub fn content_type_str(&self) -> &'static str {
        match self {
            Self::Text(_) => "text",
            Self::Image { .. } => "image",
            Self::Sticker { .. } => "sticker",
            Self::Video { .. } => "video",
            Self::Audio { .. } => "audio",
            Self::File { .. } => "file",
            Self::Location { .. } => "location",
            Self::Flex { .. } => "flex",
            Self::Call { .. } => "call",
            Self::Contact { .. } => "contact",
            Self::ChatEvent { .. } => "chatevent",
            Self::Unsupported(_) => "unsupported",
        }
    }

    pub fn preview_text(&self) -> String {
        match self {
            Self::Text(text) => text.clone(),
            Self::Image { .. } => "[Image]".to_string(),
            Self::Sticker { .. } => "[Sticker]".to_string(),
            Self::Video { .. } => "[วิดีโอ]".to_string(),
            Self::Audio { .. } => "[ข้อความเสียง]".to_string(),
            Self::File { file_name, .. } => {
                if file_name.trim().is_empty() {
                    "[ไฟล์]".to_string()
                } else {
                    format!("[ไฟล์] {file_name}")
                }
            }
            Self::Location { title, address, .. } => {
                let label = if !title.trim().is_empty() {
                    title.trim()
                } else {
                    address.trim()
                };
                if label.is_empty() {
                    "[ตำแหน่ง]".to_string()
                } else {
                    format!("[ตำแหน่ง] {label}")
                }
            }
            Self::Flex { alt_text, .. } => {
                if !alt_text.trim().is_empty() {
                    alt_text.trim().to_string()
                } else {
                    "[Flex Message]".to_string()
                }
            }
            Self::Call {
                is_video,
                is_group,
                status,
                duration_ms,
            } => format_call_label(*is_video, *is_group, status, *duration_ms),
            Self::Contact { display_name, mid } => {
                format!(
                    "[รายชื่อ] {}",
                    if !display_name.is_empty() {
                        display_name
                    } else {
                        mid
                    }
                )
            }
            Self::ChatEvent { summary } => summary.clone(),
            Self::Unsupported(label) => {
                if label.is_empty() {
                    "[Unsupported message]".to_string()
                } else {
                    format!("[{label}]")
                }
            }
        }
    }
}

/// A single chat message stored locally and rendered in the timeline.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChatMessage {
    pub id: String,
    pub chat_mid: String,
    pub sender_mid: String,
    pub sender_name: Option<String>,
    pub is_outgoing: bool,
    pub content: MessageContent,
    pub created_at: i64,
    pub is_e2ee: bool,
}

/// Authentication lifecycle state reported by the backend worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthState {
    Initializing,
    LoggedOut,
    WaitingForQrScan,
    WaitingForPinVerification(String),
    LoggedIn {
        my_mid: String,
        display_name: String,
    },
    Error(String),
}

/// Metadata and sticker IDs for a selectable LINE sticker pack.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StickerPack {
    pub package_id: String,
    pub title: String,
    pub version: String,
    pub stkopt: Option<String>,
    pub sticker_ids: Vec<String>,
}

/// Built-in default free LINE user sticker packs owned by regular LINE accounts.
pub fn default_sticker_packs() -> Vec<StickerPack> {
    vec![
        StickerPack {
            package_id: "1".to_string(),
            title: "Moon & James".to_string(),
            version: "100".to_string(),
            stkopt: None,
            sticker_ids: [
                "4", "13", "2", "10", "17", "1", "3", "5", "6", "7", "8", "9", "11", "12", "14",
                "15", "16", "100", "101", "102", "103", "104", "105", "106", "107", "108", "109",
                "110", "111", "112", "113", "114", "115", "116", "117", "118", "119", "120", "121",
                "122",
            ]
            .into_iter()
            .map(str::to_string)
            .collect(),
        },
        StickerPack {
            package_id: "2".to_string(),
            title: "Brown & Cony".to_string(),
            version: "100".to_string(),
            stkopt: None,
            sticker_ids: [
                "140", "141", "142", "143", "501", "144", "145", "146", "147", "148", "149", "150",
                "151", "152", "153", "154", "155", "156", "157", "158", "159", "160", "161", "162",
                "163", "164", "165", "166", "167", "168", "169", "170", "171", "172", "173", "174",
                "175", "176", "177", "178",
            ]
            .into_iter()
            .map(str::to_string)
            .collect(),
        },
    ]
}

/// A local full-text search hit across persisted messages.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchHit {
    pub message_id: String,
    pub chat_mid: String,
    pub chat_name: String,
    pub snippet: String,
    pub created_at: i64,
}

/// Commands dispatched from the `egui` UI thread to the async Tokio backend.
#[derive(Debug, Clone)]
pub enum UiCommand {
    RestoreSession,
    StartQrLogin,
    RefreshChats,
    SelectChat {
        chat_mid: String,
    },
    ClearActiveChat,
    SaveOpenTabs {
        json: String,
    },
    LoadOlderMessages {
        chat_mid: String,
        before_ts: i64,
    },
    SendText {
        chat_mid: String,
        text: String,
    },
    SendImage {
        chat_mid: String,
        file_path: PathBuf,
    },
    SendFile {
        chat_mid: String,
        file_path: PathBuf,
    },
    CaptureScreenshot {
        chat_mid: String,
    },
    SendSticker {
        chat_mid: String,
        package_id: String,
        sticker_id: String,
        version: String,
        stkopt: Option<String>,
    },
    RefreshStickerPacks,
    PrefetchSticker {
        sticker_id: String,
    },
    DownloadMedia {
        message_id: String,
        kind: MediaKind,
        suggested_filename: Option<String>,
        open_after: bool,
    },
    SearchLocal {
        query: String,
    },
    Logout,
}

/// Events emitted by the async Tokio backend to update UI state.
#[derive(Debug, Clone)]
pub enum BackendEvent {
    AuthStateChanged(AuthState),
    QrChallengeUpdated {
        url: String,
        pin: Option<String>,
    },
    ChatsLoaded(Vec<ChatSummary>),
    MessagesLoaded {
        chat_mid: String,
        messages: Vec<ChatMessage>,
        prepend: bool,
    },
    MessageReceived(ChatMessage),
    MediaReady {
        key: String,
        local_path: PathBuf,
    },
    SearchResults(Vec<SearchHit>),
    StickerPacksLoaded(Vec<StickerPack>),
    OpenTabsRestored {
        json: String,
    },
    ScreenshotCaptured {
        chat_mid: String,
        file_path: PathBuf,
    },
    InfoToast(String),
    ErrorToast(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_call_label_covers_one_to_one_and_group_calls() {
        // 1:1 calls
        assert_eq!(format_call_label(false, false, "NORMAL", Some(65_000)), "โทรเสียง • 1:05");
        assert_eq!(
            format_call_label(true, false, "NORMAL", Some(3_661_000)),
            "วิดีโอคอล • 1:01:01"
        );
        assert_eq!(format_call_label(false, false, "NORMAL", Some(0)), "โทรเสียง");
        assert_eq!(format_call_label(false, false, "NORMAL", None), "โทรเสียง");
        assert_eq!(format_call_label(false, false, "NO_ANSWER", None), "สายที่ไม่ได้รับ");
        assert_eq!(format_call_label(true, false, "NO_ANSWER", None), "ไม่ได้รับวิดีโอคอล");
        assert_eq!(format_call_label(false, false, "CANCELED", None), "ยกเลิกการโทร");
        assert_eq!(format_call_label(true, false, "CANCELED", None), "ยกเลิกวิดีโอคอล");
        assert_eq!(format_call_label(false, false, "REJECTED", None), "สายไม่ว่าง / ปฏิเสธสาย");
        assert_eq!(format_call_label(true, false, "BUSY", None), "สายไม่ว่าง / ปฏิเสธสาย");

        // Group calls
        assert_eq!(format_call_label(false, true, "GROUP_STARTED", None), "เริ่มโทรกลุ่ม");
        assert_eq!(format_call_label(true, true, "GROUP_STARTED", None), "เริ่มวิดีโอคอลกลุ่ม");
        assert_eq!(
            format_call_label(false, true, "GROUP_ENDED", Some(125_000)),
            "สิ้นสุดโทรกลุ่ม • 2:05"
        );
        assert_eq!(
            format_call_label(true, true, "GROUP_ENDED", None),
            "สิ้นสุดวิดีโอคอลกลุ่ม"
        );
        assert_eq!(
            format_call_label(false, true, "GROUP", Some(30_000)),
            "โทรกลุ่ม • 0:30"
        );
        assert_eq!(format_call_label(true, true, "GROUP", None), "วิดีโอคอลกลุ่ม");
    }

    #[test]
    fn preview_text_and_content_type_for_call_contact_chatevent() {
        let call = MessageContent::Call {
            is_video: false,
            is_group: false,
            status: "NORMAL".to_string(),
            duration_ms: Some(65_000),
        };
        assert_eq!(call.content_type_str(), "call");
        assert_eq!(call.preview_text(), "โทรเสียง • 1:05");

        let contact = MessageContent::Contact {
            mid: "u_somchai".to_string(),
            display_name: "สมชาย Dev".to_string(),
        };
        assert_eq!(contact.content_type_str(), "contact");
        assert_eq!(contact.preview_text(), "[รายชื่อ] สมชาย Dev");

        let contact_no_name = MessageContent::Contact {
            mid: "u_raw_mid".to_string(),
            display_name: String::new(),
        };
        assert_eq!(contact_no_name.preview_text(), "[รายชื่อ] u_raw_mid");

        let event = MessageContent::ChatEvent {
            summary: "สมชาย เชิญ นีน่า เข้ากลุ่ม".to_string(),
        };
        assert_eq!(event.content_type_str(), "chatevent");
        assert_eq!(event.preview_text(), "สมชาย เชิญ นีน่า เข้ากลุ่ม");
    }
}
