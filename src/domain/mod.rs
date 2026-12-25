pub mod automation;
pub mod management;
pub use management::*;
pub mod flex;

use std::collections::HashSet;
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
    #[serde(default)]
    pub is_muted: bool,
    #[serde(default)]
    pub is_favorite: bool,
}

/// Pinned chat room announcement displayed in a banner below the chat header.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatAnnouncement {
    pub seq: i64,
    pub chat_mid: String,
    pub message_id: Option<String>,
    pub text: String,
    pub creator_mid: Option<String>,
    pub created_at: i64,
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
            Self::File { file_name, .. } => match crate::media::display_file_name(file_name) {
                Some(clean) => format!("[ไฟล์] {clean}"),
                None => "[ไฟล์]".to_string(),
            },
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
    #[serde(default)]
    pub reply_to_message_id: Option<String>,
    #[serde(default)]
    pub is_unsent: bool,
    #[serde(default)]
    pub reactions: Vec<MessageReaction>,
}

/// One pending attachment to send together in a single ordered batch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutgoingAttachment {
    Image(PathBuf),
    File(PathBuf),
}

/// One `@mention` span inside an outgoing message.
///
/// Offsets are UTF-16 code units, matching LINE's `MENTION` metadata format.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextMentionSpan {
    pub start_utf16: usize,
    pub end_utf16: usize,
    /// Mentioned user MID, or `None` for an `@All` mention.
    pub mid: Option<String>,
}

/// A single user's reaction on a chat message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageReaction {
    pub reactor_mid: String,
    pub kind: ReactionKind,
}

/// Predefined LINE message reaction types.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ReactionKind {
    Nice,
    Love,
    Fun,
    Amazing,
    Sad,
    Omg,
}

impl ReactionKind {
    pub const ALL: [Self; 6] = [
        Self::Nice,
        Self::Love,
        Self::Fun,
        Self::Amazing,
        Self::Sad,
        Self::Omg,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Nice => "NICE",
            Self::Love => "LOVE",
            Self::Fun => "FUN",
            Self::Amazing => "AMAZING",
            Self::Sad => "SAD",
            Self::Omg => "OMG",
        }
    }

    pub fn from_str_lossy(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "nice" => Some(Self::Nice),
            "love" => Some(Self::Love),
            "fun" => Some(Self::Fun),
            "amazing" => Some(Self::Amazing),
            "sad" => Some(Self::Sad),
            "omg" => Some(Self::Omg),
            _ => None,
        }
    }

    pub fn emoji(self) -> &'static str {
        match self {
            Self::Nice => "👍",
            Self::Love => "❤️",
            Self::Fun => "😂",
            Self::Amazing => "😮",
            Self::Sad => "😢",
            Self::Omg => "🙏",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Nice => "เยี่ยม",
            Self::Love => "รัก",
            Self::Fun => "ฮา",
            Self::Amazing => "ว้าว",
            Self::Sad => "เศร้า",
            Self::Omg => "โอ้โห",
        }
    }
}

/// Per-reader high-water read marker for a conversation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadReceipt {
    pub chat_mid: String,
    pub reader_mid: String,
    pub last_read_message_id: String,
    pub read_at: i64,
}

/// Real-time backend listener connection status.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ConnectionState {
    #[default]
    Connected,
    Reconnecting {
        attempt: u32,
    },
    Disconnected(String),
}

/// Count how many distinct recipients (excluding `my_mid`) have read an outgoing `msg`.
pub fn count_message_readers(
    msg: &ChatMessage,
    all_messages: &[ChatMessage],
    receipts: &[ReadReceipt],
    my_mid: Option<&str>,
) -> usize {
    if !msg.is_outgoing {
        return 0;
    }

    let msg_num = msg.id.trim().parse::<i64>().ok();
    let mut readers: HashSet<&str> = HashSet::new();

    for receipt in receipts {
        let reader = receipt.reader_mid.trim();
        if reader.is_empty() || my_mid == Some(reader) {
            continue;
        }
        let read_id = receipt.last_read_message_id.trim();
        let has_read = match (msg_num, read_id.parse::<i64>().ok()) {
            (Some(m_num), Some(r_num)) => r_num >= m_num,
            _ => {
                if !read_id.is_empty() && read_id == msg.id {
                    true
                } else if let Some(found) = all_messages
                    .iter()
                    .find(|m| !read_id.is_empty() && m.id == read_id)
                {
                    found.created_at >= msg.created_at
                } else {
                    receipt.read_at > 0 && receipt.read_at >= msg.created_at
                }
            }
        };
        if has_read {
            readers.insert(reader);
        }
    }

    readers.len()
}

/// Format a Thai read-receipt badge label for a 1:1 or group/room conversation.
pub fn format_read_receipt_label(chat_type: ChatType, reader_count: usize) -> Option<String> {
    if reader_count == 0 {
        return None;
    }
    match chat_type {
        ChatType::User => Some("อ่านแล้ว".to_string()),
        ChatType::Group | ChatType::Room => Some(format!("อ่านแล้ว {reader_count}")),
    }
}

/// Aggregate per-user message reactions in canonical [`ReactionKind::ALL`] order.
///
/// Returns `(kind, count, reacted_by_me)` for every reaction kind with `count > 0`.
pub fn aggregate_reactions(
    reactions: &[MessageReaction],
    my_mid: Option<&str>,
) -> Vec<(ReactionKind, usize, bool)> {
    ReactionKind::ALL
        .into_iter()
        .filter_map(|kind| {
            let mut count = 0usize;
            let mut reacted_by_me = false;
            for r in reactions {
                if r.kind == kind {
                    count += 1;
                    if my_mid == Some(r.reactor_mid.as_str()) {
                        reacted_by_me = true;
                    }
                }
            }
            (count > 0).then_some((kind, count, reacted_by_me))
        })
        .collect()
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

/// Selectable incoming LINE message notification sound presets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum NotificationSoundPreset {
    #[default]
    LineChime,
    SoftPop,
    ClassicBell,
    System,
}

impl NotificationSoundPreset {
    pub const ALL: [Self; 4] = [
        Self::LineChime,
        Self::SoftPop,
        Self::ClassicBell,
        Self::System,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::LineChime => "LINE Chime",
            Self::SoftPop => "Pop",
            Self::ClassicBell => "กระดิ่ง",
            Self::System => "เสียงระบบ",
        }
    }

    pub fn cache_slug(self) -> &'static str {
        match self {
            Self::LineChime => "line_chime",
            Self::SoftPop => "soft_pop",
            Self::ClassicBell => "classic_bell",
            Self::System => "line_chime",
        }
    }
}

/// Runtime notification sound settings synchronized from UI to the backend worker.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct NotificationSoundConfig {
    pub enabled: bool,
    pub preset: NotificationSoundPreset,
    pub volume: f32,
    pub mute_active_chat: bool,
}

impl Default for NotificationSoundConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            preset: NotificationSoundPreset::LineChime,
            volume: 0.8,
            mute_active_chat: false,
        }
    }
}

impl NotificationSoundConfig {
    pub fn clamped_volume(self) -> f32 {
        if self.volume.is_finite() {
            self.volume.clamp(0.0, 1.0)
        } else {
            0.8
        }
    }
}

/// Runtime Linux OS desktop notification settings synchronized from UI to the backend worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesktopNotificationConfig {
    pub enabled: bool,
    pub hide_preview: bool,
    pub mute_active_chat: bool,
}

impl Default for DesktopNotificationConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            hide_preview: false,
            mute_active_chat: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingText {
    pub id: i64,
    pub chat_mid: String,
    pub text: String,
    pub reply_to_message_id: Option<String>,
    pub sending: bool,
}

/// Local, per-account chat organization and reusable reply text.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatTools {
    pub folders: std::collections::BTreeMap<String, HashSet<String>>,
    pub replies: std::collections::BTreeMap<String, String>,
}

/// Commands dispatched from the `egui` UI thread to the async Tokio backend.
#[derive(Debug, Clone)]
pub enum UiCommand {
    Automation(automation::Change),
    BrowseMessages {
        request: u64,
        filter: MessageFilter,
    },
    ExportChat {
        chat_mid: String,
        format: ExportFormat,
    },
    ForwardMessages {
        source: String,
        ids: Vec<String>,
        recipients: Vec<String>,
    },
    CancelDownload(String),
    SaveChatTools(ChatTools),
    SetSavedMessage {
        message_id: String,
        saved: bool,
    },
    RestoreSession,
    StartQrLogin,
    RefreshChats,
    SelectChat {
        chat_mid: String,
    },
    JumpToMessage {
        chat_mid: String,
        message_id: String,
    },
    SaveDraft {
        chat_mid: String,
        text: String,
    },
    Flush(std::sync::mpsc::Sender<()>),
    RetryText(i64),
    DiscardText(i64),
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
        reply_to_message_id: Option<String>,
        mentions: Vec<TextMentionSpan>,
    },
    ReactMessage {
        chat_mid: String,
        message_id: String,
        reaction: Option<ReactionKind>,
    },
    UnsendMessage {
        chat_mid: String,
        message_id: String,
    },
    SendImage {
        chat_mid: String,
        file_path: PathBuf,
    },
    SendFile {
        chat_mid: String,
        file_path: PathBuf,
    },
    SendAttachments {
        chat_mid: String,
        items: Vec<OutgoingAttachment>,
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
    PrefetchMedia {
        message_id: String,
        kind: MediaKind,
    },
    DownloadMedia {
        message_id: String,
        kind: MediaKind,
        suggested_filename: Option<String>,
        open_after: bool,
    },
    SaveMediaAs {
        message_id: String,
        kind: MediaKind,
        suggested_filename: Option<String>,
        cached_path: Option<PathBuf>,
    },
    ClearMediaCache,
    SearchLocal {
        query: String,
    },
    UpdateNotificationSound(NotificationSoundConfig),
    PlayTestNotificationSound {
        preset: NotificationSoundPreset,
        volume: f32,
    },
    UpdateDesktopNotification(DesktopNotificationConfig),
    PlayTestDesktopNotification,
    WindowFocusChanged(bool),
    SetChatMuted {
        chat_mid: String,
        muted: bool,
    },
    SetChatFavorite {
        chat_mid: String,
        favorite: bool,
    },
    MarkChatRead {
        chat_mid: String,
    },
    AnnounceMessage {
        chat_mid: String,
        message_id: String,
        text: String,
    },
    RemoveAnnouncement {
        chat_mid: String,
        announcement_seq: i64,
    },
    ReconnectNow,
    Logout,
}

/// Events emitted by the async Tokio backend to update UI state.
#[derive(Debug, Clone)]
pub enum BackendEvent {
    AccountDatabase(PathBuf),
    AutomationLoaded(automation::Snapshot),
    AutomationSaved(Result<(), String>),
    RemindersDue(usize),
    ForwardFinished {
        sent: usize,
        failed: Vec<String>,
    },
    BrowseResults {
        request: u64,
        messages: Vec<ChatMessage>,
        error: Option<String>,
    },
    DownloadChanged {
        attachment: Attachment,
        state: DownloadState,
    },
    AuthStateChanged(AuthState),
    QrChallengeUpdated {
        url: String,
        pin: Option<String>,
    },
    ChatToolsLoaded(ChatTools),
    SavedMessagesLoaded(Vec<SearchHit>),
    DraftsLoaded(Vec<(String, String)>),
    OutboxUpdated(PendingText),
    OutboxRemoved(i64),
    DraftSaveFailed {
        chat_mid: String,
        text: String,
    },
    MessageContext {
        chat_mid: String,
        message_id: String,
        messages: Vec<ChatMessage>,
    },
    ChatsLoaded(Vec<ChatSummary>),
    MessagesLoaded {
        chat_mid: String,
        messages: Vec<ChatMessage>,
        prepend: bool,
    },
    MessageReceived(ChatMessage),
    NotificationClicked {
        chat_mid: String,
    },
    MediaReady {
        key: String,
        local_path: PathBuf,
    },
    MediaCacheCleared {
        freed_bytes: u64,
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
    ReadReceiptsUpdated {
        chat_mid: String,
        receipts: Vec<ReadReceipt>,
    },
    MessageUnsent {
        chat_mid: String,
        message_id: String,
    },
    MessageReactionsUpdated {
        chat_mid: String,
        message_id: String,
        reactions: Vec<MessageReaction>,
    },
    AnnouncementsLoaded {
        chat_mid: String,
        announcements: Vec<ChatAnnouncement>,
    },
    ConnectionStateChanged(ConnectionState),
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

    #[test]
    fn reaction_kind_roundtrips_and_has_thai_labels() {
        for kind in ReactionKind::ALL {
            assert_eq!(ReactionKind::from_str_lossy(kind.as_str()), Some(kind));
            assert_eq!(
                ReactionKind::from_str_lossy(&kind.as_str().to_ascii_uppercase()),
                Some(kind)
            );
            assert!(!kind.emoji().is_empty());
            assert!(!kind.label().is_empty());
        }
        assert_eq!(ReactionKind::from_str_lossy("unknown"), None);
    }

    #[test]
    fn count_message_readers_handles_numeric_string_group_and_excludes_self() {
        let mk = |id: &str, is_outgoing: bool, created_at: i64| ChatMessage {
            id: id.to_string(),
            chat_mid: "c_1".to_string(),
            sender_mid: if is_outgoing { "u_me" } else { "u_a" }.to_string(),
            sender_name: None,
            is_outgoing,
            content: MessageContent::Text("hi".to_string()),
            created_at,
            is_e2ee: true,
            reply_to_message_id: None,
            is_unsent: false,
            reactions: Vec::new(),
        };

        // Numeric LINE message IDs
        let m100 = mk("1000", true, 100);
        let m200 = mk("2000", true, 200);
        let incoming = mk("1500", false, 150);
        let num_msgs = vec![m100.clone(), incoming.clone(), m200.clone()];
        let num_receipts = vec![
            ReadReceipt {
                chat_mid: "c_1".to_string(),
                reader_mid: "u_me".to_string(),
                last_read_message_id: "9999".to_string(),
                read_at: 999,
            },
            ReadReceipt {
                chat_mid: "c_1".to_string(),
                reader_mid: "u_a".to_string(),
                last_read_message_id: "1500".to_string(),
                read_at: 160,
            },
            ReadReceipt {
                chat_mid: "c_1".to_string(),
                reader_mid: "u_b".to_string(),
                last_read_message_id: "2000".to_string(),
                read_at: 210,
            },
            // Duplicate reader_mid should only count once
            ReadReceipt {
                chat_mid: "c_1".to_string(),
                reader_mid: "u_b".to_string(),
                last_read_message_id: "2500".to_string(),
                read_at: 250,
            },
        ];

        assert_eq!(count_message_readers(&incoming, &num_msgs, &num_receipts, Some("u_me")), 0);
        assert_eq!(count_message_readers(&m100, &num_msgs, &num_receipts, Some("u_me")), 2);
        assert_eq!(count_message_readers(&m200, &num_msgs, &num_receipts, Some("u_me")), 1);

        // Mock string message IDs (exact match + timeline timestamp fallback + read_at fallback)
        let s1 = mk("mock_out_1", true, 1000);
        let s2 = mk("mock_out_2", true, 2000);
        let s3 = mk("mock_out_3", true, 3000);
        let str_msgs = vec![s1.clone(), s2.clone(), s3.clone()];
        let str_receipts = vec![
            ReadReceipt {
                chat_mid: "c_1".to_string(),
                reader_mid: "u_a".to_string(),
                last_read_message_id: "mock_out_2".to_string(),
                read_at: 2100,
            },
            ReadReceipt {
                chat_mid: "c_1".to_string(),
                reader_mid: "u_b".to_string(),
                last_read_message_id: "unknown_future_id".to_string(),
                read_at: 2500,
            },
        ];
        assert_eq!(count_message_readers(&s1, &str_msgs, &str_receipts, Some("u_me")), 2);
        assert_eq!(count_message_readers(&s2, &str_msgs, &str_receipts, Some("u_me")), 2);
        assert_eq!(count_message_readers(&s3, &str_msgs, &str_receipts, Some("u_me")), 0);
    }

    #[test]
    fn format_read_receipt_label_formats_user_and_group_chats() {
        assert_eq!(format_read_receipt_label(ChatType::User, 0), None);
        assert_eq!(format_read_receipt_label(ChatType::Group, 0), None);
        assert_eq!(
            format_read_receipt_label(ChatType::User, 1).as_deref(),
            Some("อ่านแล้ว")
        );
        assert_eq!(
            format_read_receipt_label(ChatType::Group, 3).as_deref(),
            Some("อ่านแล้ว 3")
        );
        assert_eq!(
            format_read_receipt_label(ChatType::Room, 2).as_deref(),
            Some("อ่านแล้ว 2")
        );
    }

    #[test]
    fn aggregate_reactions_groups_in_canonical_order_and_marks_self() {
        let reactions = vec![
            MessageReaction {
                reactor_mid: "u_bob".to_string(),
                kind: ReactionKind::Omg,
            },
            MessageReaction {
                reactor_mid: "u_me".to_string(),
                kind: ReactionKind::Love,
            },
            MessageReaction {
                reactor_mid: "u_alice".to_string(),
                kind: ReactionKind::Nice,
            },
            MessageReaction {
                reactor_mid: "u_charlie".to_string(),
                kind: ReactionKind::Love,
            },
        ];

        let agg = aggregate_reactions(&reactions, Some("u_me"));
        assert_eq!(
            agg,
            vec![
                (ReactionKind::Nice, 1, false),
                (ReactionKind::Love, 2, true),
                (ReactionKind::Omg, 1, false),
            ]
        );
        assert!(aggregate_reactions(&[], Some("u_me")).is_empty());
    }
}
