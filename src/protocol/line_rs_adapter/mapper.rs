use std::collections::HashMap;

use line_rs::client::{ReactionType, TalkMessage};
use line_rs::Value;
use tokio::sync::RwLock;

use crate::domain::{
    ChatAnnouncement, ChatMessage, ChatType, MessageContent, ReactionKind, ReadReceipt,
};

use super::cache_raw_message_locked;

pub(super) async fn map_talk_message_with_caches(
    msg: &TalkMessage,
    chat_mid_override: Option<&str>,
    raw_messages: &RwLock<HashMap<String, Value>>,
    contact_names: &RwLock<HashMap<String, String>>,
) -> ChatMessage {
    let id = msg.id().to_string();
    let computed_chat_mid = msg.chat_mid();
    let chat_mid = match chat_mid_override {
        Some(override_mid) if !override_mid.is_empty() => override_mid.to_string(),
        _ if !computed_chat_mid.is_empty() => computed_chat_mid,
        _ => msg.to().id,
    };
    let sender_mid = msg.from().id;
    let is_outgoing = msg.is_my_message();
    let sender_name = contact_names.read().await.get(&sender_mid).cloned();

    let created_at = msg.raw["createdTime"]
        .as_i64()
        .filter(|t| *t > 0)
        .or_else(|| msg.raw["deliveredTime"].as_i64().filter(|t| *t > 0))
        .unwrap_or(0);

    let is_e2ee = msg.raw["chunks"].as_list().is_some_and(|c| !c.is_empty())
        || msg.raw["contentMetadata"].get("e2eeVersion").is_some();

    let content_type = msg.content_type();
    let content = match content_type.as_str() {
        "NONE" | "" => {
            if msg.text().is_empty() && line_rs::e2ee::is_undecrypted(&msg.raw) {
                MessageContent::Unsupported("Encrypted message".to_string())
            } else {
                MessageContent::Text(msg.text().to_string())
            }
        }
        "IMAGE" => {
            if !id.is_empty() {
                cache_raw_message_locked(&mut *raw_messages.write().await, id.clone(), msg.raw.clone());
            }
            MessageContent::Image {
                message_id: id.clone(),
                local_path: None,
            }
        }
        "STICKER" => {
            let meta = msg.content_metadata();
            MessageContent::Sticker {
                package_id: meta.get("STKPKGID").cloned().unwrap_or_default(),
                sticker_id: meta.get("STKID").cloned().unwrap_or_default(),
                local_path: None,
            }
        }
        "VIDEO" => {
            if !id.is_empty() {
                cache_raw_message_locked(&mut *raw_messages.write().await, id.clone(), msg.raw.clone());
            }
            let meta = msg.content_metadata();
            let duration_ms = meta
                .get("DURATION")
                .or_else(|| meta.get("VIDLEN"))
                .and_then(|v| v.trim().parse::<u64>().ok());
            MessageContent::Video {
                message_id: id.clone(),
                duration_ms,
                preview_local_path: None,
                local_path: None,
            }
        }
        "AUDIO" => {
            if !id.is_empty() {
                cache_raw_message_locked(&mut *raw_messages.write().await, id.clone(), msg.raw.clone());
            }
            let meta = msg.content_metadata();
            let duration_ms = meta
                .get("DURATION")
                .and_then(|v| v.trim().parse::<u64>().ok());
            MessageContent::Audio {
                message_id: id.clone(),
                duration_ms,
                local_path: None,
            }
        }
        "FILE" => {
            if !id.is_empty() {
                cache_raw_message_locked(&mut *raw_messages.write().await, id.clone(), msg.raw.clone());
            }
            let (mut file_name, mut file_size) = match msg.file_info() {
                Ok(info) => (
                    info.name,
                    u64::try_from(info.size.max(0)).unwrap_or(0),
                ),
                Err(_) => {
                    let meta = msg.content_metadata();
                    let name = meta.get("FILE_NAME").cloned().unwrap_or_default();
                    let size = meta
                        .get("FILE_SIZE")
                        .and_then(|s| s.trim().parse::<u64>().ok())
                        .unwrap_or(0);
                    (name, size)
                }
            };
            if (file_name.trim().is_empty() || file_size == 0)
                && msg.raw["chunks"].as_list().is_some_and(|c| !c.is_empty())
            {
                match msg.client().base.decrypt_e2ee_data_message(&msg.raw).await {
                    Ok(payload) => {
                        let (e2ee_name, e2ee_size) = extract_file_meta_from_e2ee_payload(&payload);
                        if file_name.trim().is_empty() {
                            if let Some(name) = e2ee_name {
                                file_name = name;
                            }
                        }
                        if file_size == 0 {
                            if let Some(size) = e2ee_size {
                                file_size = size;
                            }
                        }
                    }
                    Err(err) => {
                        tracing::debug!(
                            "Failed to decrypt E2EE FILE payload metadata for message {id}: {err}"
                        );
                    }
                }
            }
            MessageContent::File {
                message_id: id.clone(),
                file_name,
                file_size,
                local_path: None,
            }
        }
        "LOCATION" => {
            if line_rs::e2ee::is_undecrypted(&msg.raw) {
                MessageContent::Unsupported("Encrypted message".to_string())
            } else {
                let loc = &msg.raw["location"];
                let title = loc["title"].as_str().unwrap_or_default().to_string();
                let address = loc["address"].as_str().unwrap_or_default().to_string();
                let latitude = loc["latitude"].as_f64().unwrap_or(0.0);
                let longitude = loc["longitude"].as_f64().unwrap_or(0.0);
                MessageContent::Location {
                    title,
                    address,
                    latitude,
                    longitude,
                }
            }
        }
        "FLEX" => {
            let (alt_text, flex_json) = match msg.flex() {
                Ok(flex_meta) => {
                    let json_str = match flex_meta.flex_json {
                        serde_json::Value::String(raw) => raw,
                        other => serde_json::to_string(&other).unwrap_or_default(),
                    };
                    (flex_meta.alt_text, json_str)
                }
                Err(_) => {
                    let meta = msg.content_metadata();
                    (
                        meta.get("ALT_TEXT").cloned().unwrap_or_default(),
                        meta.get("FLEX_JSON").cloned().unwrap_or_default(),
                    )
                }
            };
            if is_e2ee && alt_text.trim().is_empty() && flex_json.trim().is_empty() {
                MessageContent::Unsupported("Encrypted message".to_string())
            } else {
                MessageContent::Flex {
                    alt_text,
                    flex_json,
                }
            }
        }
        "CALL" => match msg.call() {
            Ok(info) => {
                let is_group = info.is_group_call();
                let is_video = if is_group {
                    matches!(info.group_media_type.as_deref(), Some("VIDEO" | "LIVE"))
                } else {
                    info.kind.as_deref() == Some("V")
                };
                let status = if is_group {
                    match info.group_event.as_deref() {
                        Some("S") => "GROUP_STARTED".to_string(),
                        Some("E") => "GROUP_ENDED".to_string(),
                        _ => "GROUP".to_string(),
                    }
                } else {
                    info.result
                        .unwrap_or_else(|| "NORMAL".to_string())
                        .to_ascii_uppercase()
                };
                let duration_ms = info
                    .duration_ms
                    .and_then(|d| u64::try_from(d).ok())
                    .filter(|d| *d > 0);
                MessageContent::Call {
                    is_video,
                    is_group,
                    status,
                    duration_ms,
                }
            }
            Err(_) => {
                if is_e2ee {
                    MessageContent::Unsupported("Encrypted message".to_string())
                } else {
                    MessageContent::Call {
                        is_video: false,
                        is_group: false,
                        status: "NORMAL".to_string(),
                        duration_ms: None,
                    }
                }
            }
        },
        "CONTACT" => {
            let (mid, mut display_name) = match msg.shared_contact() {
                Ok(info) => (info.mid, info.display_name),
                Err(_) => {
                    let meta = msg.content_metadata();
                    (
                        meta.get("mid").cloned().unwrap_or_default(),
                        meta.get("displayName").cloned().unwrap_or_default(),
                    )
                }
            };
            if display_name.trim().is_empty() && !mid.is_empty() {
                if let Some(cached) = contact_names.read().await.get(&mid) {
                    display_name = cached.clone();
                }
            }
            if is_e2ee && mid.trim().is_empty() && display_name.trim().is_empty() {
                MessageContent::Unsupported("Encrypted message".to_string())
            } else {
                MessageContent::Contact { mid, display_name }
            }
        }
        "CHATEVENT" => {
            let names_snapshot = contact_names.read().await.clone();
            let (loc_key, raw_args) = match msg.chat_event() {
                Ok(info) => (info.loc_key, info.loc_args),
                Err(_) => {
                    let meta = msg.content_metadata();
                    let args = meta
                        .get("LOC_ARGS")
                        .map(|a| a.split('\u{1e}').map(str::to_string).collect())
                        .unwrap_or_default();
                    (meta.get("LOC_KEY").cloned(), args)
                }
            };
            let resolved_args: Vec<String> = raw_args
                .iter()
                .map(|arg| resolve_chat_event_arg(arg, &names_snapshot))
                .filter(|s| !s.is_empty())
                .collect();
            MessageContent::ChatEvent {
                summary: format_chat_event_summary(loc_key.as_deref(), &resolved_args),
            }
        }
        other => MessageContent::Unsupported(other.to_string()),
    };

    ChatMessage {
        id,
        chat_mid,
        sender_mid,
        sender_name,
        is_outgoing,
        content,
        created_at,
        is_e2ee,
        reply_to_message_id: msg.reply_target(),
        is_unsent: false,
        reactions: Vec::new(),
    }
}

fn is_user_mid_token(token: &str) -> bool {
    let trimmed = token.trim();
    trimmed.starts_with('u')
        && trimmed.len() >= 2
        && !trimmed.chars().any(char::is_whitespace)
}

pub(super) fn collect_chatevent_mids(loc_args: &[String], out: &mut Vec<String>) {
    for arg in loc_args {
        let trimmed = arg.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.contains(',') {
            let parts: Vec<&str> = trimmed.split(',').map(str::trim).collect();
            if !parts.is_empty() && parts.iter().all(|p| is_user_mid_token(p)) {
                for p in parts {
                    out.push(p.to_string());
                }
                continue;
            }
        }
        if is_user_mid_token(trimmed) {
            out.push(trimmed.to_string());
        }
    }
}

pub(super) fn resolve_chat_event_arg(arg: &str, contact_names: &HashMap<String, String>) -> String {
    let trimmed = arg.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed.contains(',') {
        let parts: Vec<&str> = trimmed.split(',').map(str::trim).collect();
        if !parts.is_empty() && parts.iter().all(|p| is_user_mid_token(p)) {
            let resolved: Vec<String> = parts
                .into_iter()
                .map(|p| {
                    contact_names
                        .get(p)
                        .cloned()
                        .unwrap_or_else(|| p.to_string())
                })
                .collect();
            return resolved.join(", ");
        }
    }
    if is_user_mid_token(trimmed) {
        if let Some(name) = contact_names.get(trimmed) {
            return name.clone();
        }
    }
    trimmed.to_string()
}

/// Map LINE `CHATEVENT` localization keys (`LOC_KEY`) and resolved arguments into natural Thai.
pub(super) fn format_chat_event_summary(loc_key: Option<&str>, resolved_args: &[String]) -> String {
    let args: Vec<&str> = resolved_args
        .iter()
        .map(String::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();

    match loc_key.map(str::trim) {
        Some("C_MI" | "B_MI") => {
            if args.len() >= 2 {
                format!("{} เชิญ {} เข้ากลุ่ม", args[0], args[1])
            } else if args.len() == 1 {
                format!("{} เข้าร่วมกลุ่ม", args[0])
            } else {
                "มีการเชิญสมาชิกเข้ากลุ่ม".to_string()
            }
        }
        Some("C_MJ" | "B_MJ") => {
            if !args.is_empty() {
                format!("{} เข้าร่วมกลุ่ม", args[0])
            } else {
                "มีสมาชิกเข้าร่วมกลุ่ม".to_string()
            }
        }
        Some("C_ML" | "B_ML") => {
            if !args.is_empty() {
                format!("{} ออกจากกลุ่ม", args[0])
            } else {
                "มีสมาชิกออกจากกลุ่ม".to_string()
            }
        }
        Some("C_MK" | "B_MK") => {
            if args.len() >= 2 {
                format!("{} ลบ {} ออกจากกลุ่ม", args[0], args[1])
            } else {
                "มีการลบสมาชิกออกจากกลุ่ม".to_string()
            }
        }
        Some("C_MC" | "B_MC") => {
            if args.len() >= 2 {
                format!("{} ยกเลิกคำเชิญ {}", args[0], args[1])
            } else {
                "มีการยกเลิกคำเชิญ".to_string()
            }
        }
        Some("C_MR" | "B_MR") => {
            if args.len() >= 2 {
                format!("{} เปลี่ยนชื่อกลุ่มเป็น \"{}\"", args[0], args[1])
            } else {
                "มีการเปลี่ยนชื่อกลุ่ม".to_string()
            }
        }
        Some("C_GI" | "B_GI") => {
            if !args.is_empty() {
                format!("{} เปลี่ยนรูปโปรไฟล์กลุ่ม", args[0])
            } else {
                "มีการเปลี่ยนรูปโปรไฟล์กลุ่ม".to_string()
            }
        }
        Some("C_PN") => {
            if !args.is_empty() {
                format!("{} ปักหมุดข้อความ", args[0])
            } else {
                "มีการปักหมุดข้อความ".to_string()
            }
        }
        Some("C_PD") => {
            if !args.is_empty() {
                format!("{} ยกเลิกปักหมุดข้อความ", args[0])
            } else {
                "มีการยกเลิกปักหมุดข้อความ".to_string()
            }
        }
        _ => {
            if !args.is_empty() {
                format!("เหตุการณ์ในแชท: {}", args.join(", "))
            } else {
                format!("เหตุการณ์ในแชท ({})", loc_key.unwrap_or("SYSTEM"))
            }
        }
    }
}

pub(super) fn non_empty_trimmed(val: &Value) -> Option<String> {
    val.as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Extract `(display_name, picture_path)` across all LINE contact/user response shapes:
/// - `getContactsV3` (`GetContactV3Response`: `friendDetail.user.overriddenName`, `targetProfileDetail`)
/// - `getContactsV2` (`ContactEntry`: nested `contact.displayNameOverridden`, `contact.displayName`, `contact.picturePath`)
/// - `getContacts` / `getContact` (flat `Contact`: `displayNameOverridden`, `displayName`, `picturePath`, `thumbnailUrl`)
pub(super) fn extract_contact_info(raw: &Value) -> (Option<String>, Option<String>) {
    let display_name = non_empty_trimmed(&raw["friendDetail"]["user"]["overriddenName"])
        .or_else(|| non_empty_trimmed(&raw["contact"]["displayNameOverridden"]))
        .or_else(|| non_empty_trimmed(&raw["displayNameOverridden"]))
        .or_else(|| non_empty_trimmed(&raw["targetProfileDetail"]["profileName"]))
        .or_else(|| non_empty_trimmed(&raw["contact"]["displayName"]))
        .or_else(|| non_empty_trimmed(&raw["displayName"]))
        .or_else(|| non_empty_trimmed(&raw["profileName"]));

    let picture_path = non_empty_trimmed(&raw["targetProfileDetail"]["picturePath"])
        .or_else(|| non_empty_trimmed(&raw["contact"]["picturePath"]))
        .or_else(|| non_empty_trimmed(&raw["contact"]["thumbnailUrl"]))
        .or_else(|| non_empty_trimmed(&raw["picturePath"]))
        .or_else(|| non_empty_trimmed(&raw["thumbnailUrl"]));

    (display_name, picture_path)
}

/// Resolved LINE contact metadata extracted from batched contact RPCs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ResolvedContact {
    pub name: String,
    pub avatar_url: Option<String>,
    pub is_muted: bool,
    pub is_favorite: bool,
}

fn value_as_bool_flag(val: &Value) -> Option<bool> {
    if let Some(b) = val.as_bool() {
        return Some(b);
    }
    if let Some(s) = val.as_str().map(str::trim) {
        if s.eq_ignore_ascii_case("true") || s == "1" {
            return Some(true);
        }
        if s.eq_ignore_ascii_case("false") || s == "0" {
            return Some(false);
        }
    }
    None
}

fn value_as_positive_i64(val: &Value) -> Option<i64> {
    val.as_i64()
        .or_else(|| val.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
        .filter(|&n| n > 0)
}

/// Extract `(is_muted, is_favorite)` flags across LINE contact response shapes
/// (`getContactsV3`, `getContactsV2`, `getContacts`, `getContact`).
pub(super) fn extract_contact_flags(raw: &Value) -> (bool, bool) {
    let is_muted = value_as_bool_flag(&raw["notificationDisabled"])
        .or_else(|| value_as_bool_flag(&raw["contact"]["notificationDisabled"]))
        .or_else(|| value_as_bool_flag(&raw["notificationSettingEntry"]["notificationSetting"]["mute"]))
        .or_else(|| value_as_bool_flag(&raw["settings"]["NOTIFICATION_DISABLE"]))
        .unwrap_or(false);

    let is_favorite = value_as_positive_i64(&raw["favoriteTime"]).is_some()
        || value_as_positive_i64(&raw["contact"]["favoriteTime"]).is_some()
        || value_as_positive_i64(&raw["favoriteTimestamp"]).is_some()
        || value_as_positive_i64(&raw["contact"]["favoriteTimestamp"]).is_some()
        || value_as_bool_flag(&raw["favorite"]).unwrap_or(false)
        || value_as_bool_flag(&raw["contact"]["favorite"]).unwrap_or(false);

    (is_muted, is_favorite)
}

/// Trim, deduplicate (preserving order), filter to user MIDs (`u...`), and chunk to `<= limit.max(1)`.
pub(super) fn chunk_contact_mids(mids: &[String], limit: usize) -> Vec<Vec<String>> {
    let chunk_size = limit.max(1);
    let mut seen = std::collections::HashSet::new();
    let unique: Vec<String> = mids
        .iter()
        .map(|m| m.trim())
        .filter(|m| is_user_mid_token(m) && seen.insert((*m).to_string()))
        .map(str::to_string)
        .collect();

    unique.chunks(chunk_size).map(|c| c.to_vec()).collect()
}

/// Build a readable display name for an unnamed LINE multi-user Room (`r...`)
/// from its `contacts` list or `memberMids` mapped through `contact_names`,
/// excluding `my_mid`, joining up to 4 names with `", "` and appending ` (+N)` for extra members.
pub(super) fn extract_room_display_name(
    room: &Value,
    my_mid: Option<&str>,
    contact_names: &HashMap<String, String>,
) -> Option<String> {
    let mut names = Vec::new();

    if let Some(contacts) = room["contacts"].as_list() {
        for contact in contacts {
            let cmid = non_empty_trimmed(&contact["mid"])
                .or_else(|| non_empty_trimmed(&contact["targetUserMid"]));
            if let (Some(me), Some(mid)) = (my_mid, cmid.as_deref()) {
                if mid == me {
                    continue;
                }
            }
            let (name_opt, _) = extract_contact_info(contact);
            if let Some(name) = name_opt.or_else(|| {
                cmid.as_deref()
                    .and_then(|m| contact_names.get(m))
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
            }) {
                names.push(name);
            }
        }
    }

    if names.is_empty() {
        if let Some(member_mids) = room["memberMids"].as_list() {
            for mid_val in member_mids {
                let Some(mid) = non_empty_trimmed(mid_val) else {
                    continue;
                };
                if my_mid == Some(mid.as_str()) {
                    continue;
                }
                if let Some(name) = contact_names
                    .get(&mid)
                    .map(|s| s.trim())
                    .filter(|s| !s.is_empty())
                {
                    names.push(name.to_string());
                }
            }
        }
    }

    if names.is_empty() {
        return None;
    }

    if names.len() > 4 {
        let shown = names[..4].join(", ");
        let remaining = names.len() - 4;
        Some(format!("{shown} (+{remaining})"))
    } else {
        Some(names.join(", "))
    }
}

pub(super) fn parse_chat_type(mid_type: &Value, chat_mid: &str) -> ChatType {
    if let Some(s) = mid_type.as_str() {
        return match s.to_ascii_uppercase().as_str() {
            "GROUP" => ChatType::Group,
            "ROOM" => ChatType::Room,
            _ => ChatType::User,
        };
    }
    if let Some(n) = mid_type.as_i64() {
        return match n {
            1 => ChatType::Room,
            2 => ChatType::Group,
            _ => ChatType::User,
        };
    }
    if chat_mid.starts_with('c') {
        ChatType::Group
    } else if chat_mid.starts_with('r') {
        ChatType::Room
    } else {
        ChatType::User
    }
}

pub(super) fn map_line_reaction(reaction: Option<ReactionType>) -> Option<ReactionKind> {
    match reaction? {
        ReactionType::Nice => Some(ReactionKind::Nice),
        ReactionType::Love => Some(ReactionKind::Love),
        ReactionType::Fun => Some(ReactionKind::Fun),
        ReactionType::Amazing => Some(ReactionKind::Amazing),
        ReactionType::Sad => Some(ReactionKind::Sad),
        ReactionType::Omg => Some(ReactionKind::Omg),
        ReactionType::All | ReactionType::Undo => None,
    }
}

fn value_to_message_id(val: &Value) -> Option<String> {
    if let Some(s) = non_empty_trimmed(val) {
        return Some(s);
    }
    val.as_i64().filter(|&n| n > 0).map(|n| n.to_string())
}

fn value_to_timestamp(val: &Value) -> i64 {
    if let Some(n) = val.as_i64() {
        return n.max(0);
    }
    if let Some(s) = non_empty_trimmed(val) {
        if let Ok(parsed) = s.parse::<i64>() {
            return parsed.max(0);
        }
    }
    0
}

fn is_newer_read_watermark(
    cand_id: &str,
    cand_time: i64,
    curr_id: &str,
    curr_time: i64,
) -> bool {
    match (cand_id.parse::<i64>(), curr_id.parse::<i64>()) {
        (Ok(c_num), Ok(cur_num)) => {
            c_num > cur_num || (c_num == cur_num && cand_time > curr_time)
        }
        _ => cand_time >= curr_time,
    }
}

/// Parse `TalkService::getMessageReadRange` responses (`list<TMessageReadRange>` or a single
/// `TMessageReadRange` object) into per-reader [`ReadReceipt`] watermarks for `chat_mid`.
///
/// Supports both named Thrift fields (`chatId`, `ranges`, `endMessageId`, `endTime`,
/// `startMessageId`, `startTime`) and raw numeric Thrift field IDs (`"1"`, `"2"`, `"3"`, `"4"`).
pub(super) fn parse_read_range_response(chat_mid: &str, raw: &Value) -> Vec<ReadReceipt> {
    let items: Vec<&Value> = if let Some(list) = raw.as_list() {
        list.iter().collect()
    } else if raw.is_null() {
        return Vec::new();
    } else {
        vec![raw]
    };

    let mut by_reader: HashMap<String, (String, i64)> = HashMap::new();

    for item in items {
        let item_chat_id =
            non_empty_trimmed(&item["chatId"]).or_else(|| non_empty_trimmed(&item["1"]));
        if let Some(cid) = item_chat_id.as_deref() {
            if cid != chat_mid {
                continue;
            }
        }

        let ranges_val = if !item["ranges"].is_null() {
            &item["ranges"]
        } else {
            &item["2"]
        };

        for (reader_mid, entries_val) in ranges_val.entries() {
            let reader_mid = reader_mid.trim().to_string();
            if reader_mid.is_empty() {
                continue;
            }

            let entries: Vec<&Value> = if let Some(list) = entries_val.as_list() {
                list.iter().collect()
            } else if entries_val.is_null() {
                continue;
            } else {
                vec![entries_val]
            };

            for entry in entries {
                let end_id = value_to_message_id(&entry["endMessageId"])
                    .or_else(|| value_to_message_id(&entry["2"]))
                    .or_else(|| value_to_message_id(&entry["startMessageId"]))
                    .or_else(|| value_to_message_id(&entry["1"]));
                let Some(last_read_message_id) = end_id else {
                    continue;
                };
                let read_at = value_to_timestamp(&entry["endTime"])
                    .max(value_to_timestamp(&entry["4"]))
                    .max(value_to_timestamp(&entry["startTime"]))
                    .max(value_to_timestamp(&entry["3"]));

                match by_reader.get_mut(&reader_mid) {
                    Some((existing_id, existing_ts)) => {
                        if is_newer_read_watermark(
                            &last_read_message_id,
                            read_at,
                            existing_id,
                            *existing_ts,
                        ) {
                            *existing_id = last_read_message_id;
                            *existing_ts = read_at;
                        }
                    }
                    None => {
                        by_reader.insert(reader_mid.clone(), (last_read_message_id, read_at));
                    }
                }
            }
        }
    }

    let mut receipts: Vec<ReadReceipt> = by_reader
        .into_iter()
        .map(|(reader_mid, (last_read_message_id, read_at))| ReadReceipt {
            chat_mid: chat_mid.to_string(),
            reader_mid,
            last_read_message_id,
            read_at,
        })
        .collect();
    receipts.sort_by(|a, b| a.reader_mid.cmp(&b.reader_mid));
    receipts
}

fn extract_announcement_message_id(link: &str) -> Option<String> {
    let (_, query) = link.split_once('?')?;
    for pair in query.split('&') {
        if let Some(val) = pair.strip_prefix("messageId=") {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

/// Parse `TalkService::getChatRoomAnnouncements` response into [`ChatAnnouncement`] entries
/// sorted newest-first (`created_at DESC, seq DESC`).
pub(super) fn parse_announcements_response(chat_mid: &str, raw: &Value) -> Vec<ChatAnnouncement> {
    let items: Vec<&Value> = if let Some(list) = raw.as_list() {
        list.iter().collect()
    } else if raw.is_null() {
        return Vec::new();
    } else {
        vec![raw]
    };

    let mut announcements = Vec::new();
    for item in items {
        let Some(seq) = item["announcementSeq"]
            .as_i64()
            .or_else(|| item["1"].as_i64())
        else {
            continue;
        };
        let contents = if !item["contents"].is_null() {
            &item["contents"]
        } else {
            &item["3"]
        };
        let text = non_empty_trimmed(&contents["text"])
            .or_else(|| non_empty_trimmed(&contents["2"]))
            .unwrap_or_default();
        if text.is_empty() {
            continue;
        }
        let link = non_empty_trimmed(&contents["link"])
            .or_else(|| non_empty_trimmed(&contents["3"]));
        let message_id = link.as_deref().and_then(extract_announcement_message_id);
        let creator_mid = non_empty_trimmed(&item["creatorMid"])
            .or_else(|| non_empty_trimmed(&item["4"]));
        let created_at = value_to_timestamp(&item["createdTime"])
            .max(value_to_timestamp(&item["5"]));

        announcements.push(ChatAnnouncement {
            seq,
            chat_mid: chat_mid.to_string(),
            message_id,
            text,
            creator_mid,
            created_at,
        });
    }

    announcements.sort_by(|a, b| b.created_at.cmp(&a.created_at).then_with(|| b.seq.cmp(&a.seq)));
    announcements
}

pub(super) fn extract_file_meta_from_e2ee_payload(
    payload: &serde_json::Value,
) -> (Option<String>, Option<u64>) {
    let file_name = ["fileName", "FILE_NAME", "file_name", "name"]
        .iter()
        .find_map(|key| {
            payload
                .get(*key)
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        });
    let file_size = ["fileSize", "FILE_SIZE", "file_size", "size"]
        .iter()
        .find_map(|key| {
            let val = payload.get(*key)?;
            val.as_u64()
                .filter(|&n| n > 0)
                .or_else(|| {
                    val.as_str()
                        .and_then(|s| s.trim().parse::<u64>().ok())
                        .filter(|&n| n > 0)
                })
        });
    (file_name, file_size)
}

/// Compute exponential auto-reconnect backoff in seconds (`2, 4, 8, 16, 30, 30, ...`).
pub fn reconnect_backoff_secs(attempt: u32) -> u64 {
    let shift = attempt.saturating_sub(1).min(4);
    (2u64 << shift).min(30)
}

#[cfg(test)]
mod tests {
    use super::extract_file_meta_from_e2ee_payload;

    #[test]
    fn extract_file_meta_from_e2ee_payload_supports_camel_upper_and_string_size() {
        let camel = serde_json::json!({
            "keyMaterial": "abc",
            "fileName": "รายงาน.pdf",
            "fileSize": 4096
        });
        assert_eq!(
            extract_file_meta_from_e2ee_payload(&camel),
            (Some("รายงาน.pdf".to_string()), Some(4096))
        );

        let upper_str = serde_json::json!({
            "FILE_NAME": "  budget.xlsx  ",
            "FILE_SIZE": " 2048 "
        });
        assert_eq!(
            extract_file_meta_from_e2ee_payload(&upper_str),
            (Some("budget.xlsx".to_string()), Some(2048))
        );

        let snake_and_fallback = serde_json::json!({
            "file_name": "",
            "name": "notes.txt",
            "file_size": 0,
            "size": "512"
        });
        assert_eq!(
            extract_file_meta_from_e2ee_payload(&snake_and_fallback),
            (Some("notes.txt".to_string()), Some(512))
        );

        let empty = serde_json::json!({ "keyMaterial": "only_key" });
        assert_eq!(extract_file_meta_from_e2ee_payload(&empty), (None, None));
    }
}
