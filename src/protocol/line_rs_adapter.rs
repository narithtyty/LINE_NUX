use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, Context, Result};
use async_trait::async_trait;
use line_rs::base::ClientEvent as BaseEvent;
use line_rs::client::{
    ClientEvent as HighLevelEvent, InitOptions, ListenHandle, ListenOptions, MessageInput,
    SentMedia, TalkMessage,
};
use line_rs::obs::{MediaOptions, ObjType, ObsFile};
use line_rs::service::talk::{GetChatsOptions, MessageBoxQuery};
use line_rs::storage::{FileStorage, Storage, StorageValue};
use line_rs::{tv, Client, Device, Value};
use tokio::sync::{mpsc, Mutex, RwLock, Semaphore};
use tokio::task::{JoinHandle, JoinSet};
use tracing::{debug, warn};

use crate::config::set_private_permissions;
use crate::domain::{ChatMessage, ChatSummary, ChatType, MessageContent, StickerPack};
use crate::media::avatar_cdn_url;
use crate::protocol::{LineBackend, LoginProfile};

const AUTH_TOKEN_KEY: &str = "line_nux_auth_token";

/// Wrapper around `line_rs::storage::FileStorage` that enforces `0o600` file
/// permissions on Unix after creation and after every mutating write.
pub struct PrivateFileStorage {
    inner: FileStorage,
    path: PathBuf,
}

impl PrivateFileStorage {
    /// Open or create the session storage file at `path` and lock down permissions to `0o600`.
    pub fn new(path: impl AsRef<Path>) -> line_rs::Result<Self> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let inner = FileStorage::new(&path)?;
        enforce_private(&path)?;
        Ok(Self { inner, path })
    }
}

fn enforce_private(path: &Path) -> line_rs::Result<()> {
    set_private_permissions(path).map_err(|err| line_rs::Error::Internal {
        kind: "StoragePermission".to_string(),
        message: err.to_string(),
    })
}

#[async_trait]
impl Storage for PrivateFileStorage {
    async fn set(&self, key: &str, value: StorageValue) -> line_rs::Result<()> {
        self.inner.set(key, value).await?;
        enforce_private(&self.path)
    }

    async fn get(&self, key: &str) -> line_rs::Result<Option<StorageValue>> {
        self.inner.get(key).await
    }

    async fn delete(&self, key: &str) -> line_rs::Result<()> {
        self.inner.delete(key).await?;
        enforce_private(&self.path)
    }

    async fn clear(&self) -> line_rs::Result<()> {
        self.inner.clear().await?;
        enforce_private(&self.path)
    }

    async fn get_all(&self) -> line_rs::Result<serde_json::Map<String, StorageValue>> {
        self.inner.get_all().await
    }
}

/// Real LINE protocol adapter backed by `line-rs`.
pub struct LineRsAdapter {
    session_path: PathBuf,
    http: reqwest::Client,
    client: Arc<RwLock<Option<Client>>>,
    listen_handle: Arc<Mutex<Option<ListenHandle>>>,
    forward_tasks: Arc<Mutex<Vec<JoinHandle<()>>>>,
    raw_messages: Arc<RwLock<HashMap<String, Value>>>,
    contact_names: Arc<RwLock<HashMap<String, String>>>,
}

impl LineRsAdapter {
    pub fn new(session_path: PathBuf) -> Self {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap_or_default();
        Self {
            session_path,
            http,
            client: Arc::new(RwLock::new(None)),
            listen_handle: Arc::new(Mutex::new(None)),
            forward_tasks: Arc::new(Mutex::new(Vec::new())),
            raw_messages: Arc::new(RwLock::new(HashMap::new())),
            contact_names: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    async fn active_client(&self) -> Result<Client> {
        let guard = self.client.read().await;
        guard
            .clone()
            .ok_or_else(|| anyhow!("LINE client is not logged in"))
    }

    fn build_init_options(&self) -> Result<InitOptions> {
        let storage = PrivateFileStorage::new(&self.session_path).with_context(|| {
            format!(
                "failed to initialize private session storage at {}",
                self.session_path.display()
            )
        })?;
        Ok(InitOptions::new(Device::DesktopWin)
            .device_name("LINE_NUX Ubuntu")
            .storage(storage))
    }

    async fn persist_auth_token(&self, token: &str) -> Result<()> {
        let storage = PrivateFileStorage::new(&self.session_path)
            .context("failed to open session storage to persist auth token")?;
        storage
            .set(AUTH_TOKEN_KEY, StorageValue::String(token.to_string()))
            .await
            .context("failed to persist auth token")?;
        Ok(())
    }

    async fn resolve_profile(client: &Client) -> LoginProfile {
        match client.get_my_profile().await {
            Ok(profile) => {
                let my_mid = profile["mid"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .or_else(|| client.mid())
                    .unwrap_or_else(|| "unknown_mid".to_string());
                let display_name = profile["displayName"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| "LINE User".to_string());
                LoginProfile {
                    my_mid,
                    display_name,
                }
            }
            Err(err) => {
                warn!("get_my_profile failed, falling back to client.mid(): {err}");
                LoginProfile {
                    my_mid: client.mid().unwrap_or_else(|| "unknown_mid".to_string()),
                    display_name: "LINE User".to_string(),
                }
            }
        }
    }

    async fn map_talk_message(
        &self,
        msg: &TalkMessage,
        chat_mid_override: Option<&str>,
    ) -> ChatMessage {
        map_talk_message_with_caches(
            msg,
            chat_mid_override,
            &self.raw_messages,
            &self.contact_names,
        )
        .await
    }

    async fn stop_listening(&self) {
        {
            let mut handle = self.listen_handle.lock().await;
            if let Some(h) = handle.take() {
                h.abort();
            }
        }
        {
            let mut tasks = self.forward_tasks.lock().await;
            for task in tasks.drain(..) {
                task.abort();
            }
        }
    }

    /// Resolve a batch of user MIDs (`u...`) into `(display_name, avatar_url)` using
    /// `TalkService` (`getContactsV2` -> `getContacts` -> `getContact` fallback) and
    /// cache all resolved names in `self.contact_names`.
    async fn resolve_contacts_batch(
        &self,
        client: &Client,
        mids: &[String],
    ) -> HashMap<String, (String, Option<String>)> {
        const CHUNK_SIZE: usize = 100;
        const MAX_SINGLE_LOOKUPS: usize = 15;

        let mut seen = HashSet::new();
        let unique_mids: Vec<String> = mids
            .iter()
            .map(|m| m.trim().to_string())
            .filter(|m| !m.is_empty() && m.starts_with('u') && seen.insert(m.clone()))
            .collect();

        if unique_mids.is_empty() {
            return HashMap::new();
        }

        let mut resolved: HashMap<String, (String, Option<String>)> = HashMap::new();
        let mut single_lookups = 0usize;

        for chunk in unique_mids.chunks(CHUNK_SIZE) {
            // 1. Try getContactsV2 (returns GetContactsV2Response { contacts: map<mid, ContactEntry> })
            match client.base.talk().get_contacts_v2(chunk).await {
                Ok(res) => {
                    for (mid, entry) in res["contacts"].entries() {
                        if mid.is_empty() {
                            continue;
                        }
                        let (name_opt, pic_opt) = extract_contact_info(entry);
                        if let Some(name) = name_opt {
                            let avatar_url = pic_opt.map(|p| avatar_cdn_url(&p));
                            resolved.insert(mid, (name, avatar_url));
                        }
                    }
                }
                Err(err) => {
                    debug!("get_contacts_v2 failed for {} mids: {err}", chunk.len());
                }
            }

            // 2. For any still-unresolved MIDs in this chunk, try getContacts (returns list<Contact>)
            let missing_after_v2: Vec<String> = chunk
                .iter()
                .filter(|mid| !resolved.contains_key(mid.as_str()))
                .cloned()
                .collect();

            if !missing_after_v2.is_empty() {
                match client.base.talk().get_contacts(&missing_after_v2).await {
                    Ok(res) => {
                        for item in res.as_list().unwrap_or_default() {
                            let Some(mid) = non_empty_trimmed(&item["mid"])
                                .or_else(|| non_empty_trimmed(&item["targetUserMid"]))
                            else {
                                continue;
                            };
                            let (name_opt, pic_opt) = extract_contact_info(item);
                            if let Some(name) = name_opt {
                                let avatar_url = pic_opt.map(|p| avatar_cdn_url(&p));
                                resolved.insert(mid, (name, avatar_url));
                            }
                        }
                    }
                    Err(err) => {
                        debug!(
                            "get_contacts failed for {} mids: {err}",
                            missing_after_v2.len()
                        );
                    }
                }
            }

            // 3. For any still-unresolved MIDs, try getContact one-by-one (capped to avoid rate limits)
            for mid in chunk {
                if resolved.contains_key(mid.as_str()) {
                    continue;
                }
                if single_lookups >= MAX_SINGLE_LOOKUPS {
                    break;
                }
                single_lookups += 1;
                match client.base.talk().get_contact(mid).await {
                    Ok(val) => {
                        let (name_opt, pic_opt) = extract_contact_info(&val);
                        if let Some(name) = name_opt {
                            let avatar_url = pic_opt.map(|p| avatar_cdn_url(&p));
                            resolved.insert(mid.clone(), (name, avatar_url));
                        }
                    }
                    Err(err) => {
                        debug!("get_contact failed for {mid}: {err}");
                    }
                }
            }
        }

        if !resolved.is_empty() {
            let mut names = self.contact_names.write().await;
            for (mid, (name, _)) in &resolved {
                names.insert(mid.clone(), name.clone());
            }
        }

        resolved
    }
}

#[async_trait]
impl LineBackend for LineRsAdapter {
    async fn restore_session(&self) -> Result<Option<LoginProfile>> {
        if !self.session_path.exists() {
            return Ok(None);
        }

        let storage = match PrivateFileStorage::new(&self.session_path) {
            Ok(s) => s,
            Err(err) => {
                warn!("Unable to open session file for restoration: {err}");
                return Ok(None);
            }
        };

        let saved_token = match storage.get_string(AUTH_TOKEN_KEY).await {
            Ok(Some(t)) if !t.trim().is_empty() => t,
            Ok(_) => match storage.get_string("authToken").await {
                Ok(Some(t)) if !t.trim().is_empty() => t,
                _ => return Ok(None),
            },
            Err(err) => {
                warn!("Failed to read stored auth token: {err}");
                return Ok(None);
            }
        };

        let refresh_token = storage.get_string("refreshToken").await.ok().flatten();
        let token_input = match refresh_token {
            Some(rt) if !rt.trim().is_empty() => serde_json::json!({
                "accessToken": saved_token,
                "refreshToken": rt,
            })
            .to_string(),
            _ => saved_token,
        };

        let init = self.build_init_options()?;
        match line_rs::client::login_with_auth_token(&token_input, init).await {
            Ok(client) => {
                if let Some(current_token) = client.auth_token() {
                    if let Err(err) = self.persist_auth_token(&current_token).await {
                        warn!("Failed to re-persist refreshed auth token: {err}");
                    }
                }
                let profile = Self::resolve_profile(&client).await;
                if !profile.my_mid.is_empty() && !profile.display_name.is_empty() {
                    let mut names = self.contact_names.write().await;
                    names.insert(profile.my_mid.clone(), profile.display_name.clone());
                }
                {
                    let mut guard = self.client.write().await;
                    *guard = Some(client);
                }
                Ok(Some(profile))
            }
            Err(err) => {
                warn!("Stored LINE session is invalid or expired; falling back to QR login: {err}");
                Ok(None)
            }
        }
    }

    async fn login_with_qr(
        &self,
        on_qr: Arc<dyn Fn(String) + Send + Sync>,
        on_pin: Arc<dyn Fn(String) + Send + Sync>,
    ) -> Result<LoginProfile> {
        let init = self.build_init_options()?;
        let qr_cb = Arc::clone(&on_qr);
        let pin_cb = Arc::clone(&on_pin);

        let client = line_rs::client::login_with_qr(
            init,
            move |url| qr_cb(url),
            move |pin| pin_cb(pin),
        )
        .await
        .context("LINE QR login failed")?;

        if let Some(token) = client.auth_token() {
            if let Err(err) = self.persist_auth_token(&token).await {
                warn!("Failed to save LINE auth token after QR login: {err}");
            }
        }

        let profile = Self::resolve_profile(&client).await;
        if !profile.my_mid.is_empty() && !profile.display_name.is_empty() {
            let mut names = self.contact_names.write().await;
            names.insert(profile.my_mid.clone(), profile.display_name.clone());
        }
        {
            let mut guard = self.client.write().await;
            *guard = Some(client);
        }
        Ok(profile)
    }

    async fn fetch_chats(&self) -> Result<Vec<ChatSummary>> {
        let client = self.active_client().await?;
        let mut by_mid: HashMap<String, ChatSummary> = HashMap::new();

        // 1. Fetch contacts / friends
        let mut resolved_user_names = 0usize;
        match client.fetch_users().await {
            Ok(users) => {
                let mut names = self.contact_names.write().await;
                for user in users {
                    let mid = if !user.mid().is_empty() {
                        user.mid().to_string()
                    } else if let Some(m) = non_empty_trimmed(&user.raw["mid"])
                        .or_else(|| non_empty_trimmed(&user.raw["contact"]["mid"]))
                    {
                        m
                    } else {
                        continue;
                    };

                    let (name_opt, pic_opt) = extract_contact_info(&user.raw);
                    let display_name = if let Some(name) = name_opt {
                        resolved_user_names += 1;
                        names.insert(mid.clone(), name.clone());
                        name
                    } else {
                        mid.clone()
                    };

                    let avatar_url = pic_opt.map(|p| avatar_cdn_url(&p));
                    by_mid.entry(mid.clone()).or_insert_with(|| ChatSummary {
                        chat_mid: mid,
                        name: display_name,
                        chat_type: ChatType::User,
                        avatar_url,
                        avatar_local_path: None,
                        last_message_preview: String::new(),
                        last_message_at: 0,
                        unread_count: 0,
                        is_e2ee_enabled: false,
                    });
                }
            }
            Err(err) => {
                warn!("fetch_users failed during chat list refresh: {err}");
            }
        }

        if resolved_user_names == 0 {
            match client
                .base
                .talk()
                .get_all_contact_ids(tv!({"syncReason": "INTERNAL"}))
                .await
            {
                Ok(res) => {
                    let all_mids: Vec<String> = res
                        .as_list()
                        .unwrap_or_default()
                        .iter()
                        .filter_map(non_empty_trimmed)
                        .collect();
                    let resolved = self.resolve_contacts_batch(&client, &all_mids).await;
                    for (mid, (name, avatar_url)) in resolved {
                        by_mid
                            .entry(mid.clone())
                            .and_modify(|existing| {
                                if existing.name.is_empty() || existing.name == existing.chat_mid {
                                    existing.name = name.clone();
                                }
                                if existing.avatar_url.is_none() && avatar_url.is_some() {
                                    existing.avatar_url = avatar_url.clone();
                                }
                            })
                            .or_insert_with(|| ChatSummary {
                                chat_mid: mid,
                                name,
                                chat_type: ChatType::User,
                                avatar_url,
                                avatar_local_path: None,
                                last_message_preview: String::new(),
                                last_message_at: 0,
                                unread_count: 0,
                                is_e2ee_enabled: false,
                            });
                    }
                }
                Err(err) => {
                    warn!("get_all_contact_ids fallback failed during chat list refresh: {err}");
                }
            }
        }

        // 2. Fetch joined group chats
        match client.fetch_joined_chats().await {
            Ok(groups) => {
                for group in groups {
                    let mid = if !group.mid().is_empty() {
                        group.mid().to_string()
                    } else if let Some(m) = non_empty_trimmed(&group.raw["chatMid"])
                        .or_else(|| non_empty_trimmed(&group.raw["mid"]))
                    {
                        m
                    } else {
                        continue;
                    };
                    let name = if !group.name().trim().is_empty() {
                        group.name().trim().to_string()
                    } else {
                        non_empty_trimmed(&group.raw["chatName"])
                            .or_else(|| non_empty_trimmed(&group.raw["name"]))
                            .unwrap_or_else(|| mid.clone())
                    };
                    let avatar_url =
                        non_empty_trimmed(&group.raw["picturePath"]).map(|p| avatar_cdn_url(&p));

                    by_mid
                        .entry(mid.clone())
                        .and_modify(|existing| {
                            if !name.is_empty() && name != mid {
                                existing.name = name.clone();
                            }
                            existing.chat_type = ChatType::Group;
                            if avatar_url.is_some() {
                                existing.avatar_url = avatar_url.clone();
                            }
                        })
                        .or_insert_with(|| ChatSummary {
                            chat_mid: mid,
                            name,
                            chat_type: ChatType::Group,
                            avatar_url,
                            avatar_local_path: None,
                            last_message_preview: String::new(),
                            last_message_at: 0,
                            unread_count: 0,
                            is_e2ee_enabled: false,
                        });
                }
            }
            Err(err) => {
                warn!("fetch_joined_chats failed during chat list refresh: {err}");
            }
        }

        // 3. Fetch message boxes (unread counts + latest message preview/timestamps)
        let query = MessageBoxQuery {
            active_only: true,
            limit: 100,
            with_unread_count: true,
            last_messages: 1,
            ..Default::default()
        };
        match client.base.talk().message_box_page(&query).await {
            Ok(page) => {
                let boxes = page["messageBoxes"].as_list().unwrap_or_default();
                let names_snapshot = self.contact_names.read().await.clone();

                for msg_box in boxes {
                    let chat_mid = match msg_box["id"].as_str() {
                        Some(id) if !id.is_empty() => id.to_string(),
                        _ => continue,
                    };
                    let chat_type = parse_chat_type(&msg_box["midType"], &chat_mid);
                    let unread_count = msg_box["unreadCount"]
                        .as_i64()
                        .and_then(|v| u32::try_from(v.max(0)).ok())
                        .unwrap_or(0);
                    let mut last_ts = msg_box["lastDeliveredMessageId"]["deliveredTime"]
                        .as_i64()
                        .unwrap_or(0);
                    let mut preview = String::new();
                    let mut is_e2ee = false;

                    if let Some(last_raw) = msg_box["lastMessages"]
                        .as_list()
                        .and_then(|list| list.first())
                    {
                        let talk_msg = match TalkMessage::from_raw(client.clone(), last_raw.clone())
                            .await
                        {
                            Ok(m) => m,
                            Err(err) => {
                                debug!("Failed to decrypt message box preview for {chat_mid}: {err}");
                                TalkMessage::new(client.clone(), last_raw.clone())
                            }
                        };
                        let mapped = self.map_talk_message(&talk_msg, Some(&chat_mid)).await;
                        preview = mapped.content.preview_text();
                        if mapped.created_at > last_ts {
                            last_ts = mapped.created_at;
                        }
                        is_e2ee = mapped.is_e2ee;
                    }

                    by_mid
                        .entry(chat_mid.clone())
                        .and_modify(|existing| {
                            existing.chat_type = chat_type;
                            existing.unread_count = unread_count;
                            if last_ts >= existing.last_message_at {
                                existing.last_message_at = last_ts;
                                if !preview.is_empty() {
                                    existing.last_message_preview = preview.clone();
                                }
                            }
                            if is_e2ee {
                                existing.is_e2ee_enabled = true;
                            }
                        })
                        .or_insert_with(|| {
                            let fallback_name = names_snapshot
                                .get(&chat_mid)
                                .cloned()
                                .unwrap_or_else(|| chat_mid.clone());
                            ChatSummary {
                                chat_mid,
                                name: fallback_name,
                                chat_type,
                                avatar_url: None,
                                avatar_local_path: None,
                                last_message_preview: preview,
                                last_message_at: last_ts,
                                unread_count,
                                is_e2ee_enabled: is_e2ee,
                            }
                        });
                }
            }
            Err(err) => {
                warn!("message_box_page failed during chat list refresh: {err}");
            }
        }

        // 4. Resolve any remaining chats that still have empty or raw MID names
        let mut unresolved_users = Vec::new();
        let mut unresolved_groups = Vec::new();
        let mut unresolved_rooms = Vec::new();

        for chat in by_mid.values() {
            if !chat.name.is_empty() && chat.name != chat.chat_mid {
                continue;
            }
            if chat.chat_type == ChatType::Group || chat.chat_mid.starts_with('c') {
                unresolved_groups.push(chat.chat_mid.clone());
            } else if chat.chat_type == ChatType::Room || chat.chat_mid.starts_with('r') {
                unresolved_rooms.push(chat.chat_mid.clone());
            } else if chat.chat_type == ChatType::User || chat.chat_mid.starts_with('u') {
                unresolved_users.push(chat.chat_mid.clone());
            }
        }

        if !unresolved_users.is_empty() {
            let resolved = self.resolve_contacts_batch(&client, &unresolved_users).await;
            for (mid, (name, avatar_url)) in resolved {
                if let Some(chat) = by_mid.get_mut(&mid) {
                    chat.name = name;
                    if chat.avatar_url.is_none() && avatar_url.is_some() {
                        chat.avatar_url = avatar_url;
                    }
                }
            }
        }

        if !unresolved_groups.is_empty() {
            for chunk in unresolved_groups.chunks(50) {
                match client
                    .base
                    .talk()
                    .get_chats(GetChatsOptions {
                        chat_mids: chunk.to_vec(),
                        with_invitees: Some(false),
                        with_members: Some(false),
                    })
                    .await
                {
                    Ok(res) => {
                        for item in res["chats"].as_list().unwrap_or_default() {
                            let Some(mid) = non_empty_trimmed(&item["chatMid"])
                                .or_else(|| non_empty_trimmed(&item["mid"]))
                            else {
                                continue;
                            };
                            let name_opt = non_empty_trimmed(&item["chatName"])
                                .or_else(|| non_empty_trimmed(&item["name"]));
                            let avatar_url = non_empty_trimmed(&item["picturePath"])
                                .map(|p| avatar_cdn_url(&p));
                            if let Some(chat) = by_mid.get_mut(&mid) {
                                if let Some(name) = name_opt {
                                    chat.name = name;
                                }
                                if chat.avatar_url.is_none() && avatar_url.is_some() {
                                    chat.avatar_url = avatar_url;
                                }
                            }
                        }
                    }
                    Err(err) => {
                        warn!(
                            "get_chats failed while resolving {} group names: {err}",
                            chunk.len()
                        );
                    }
                }
            }
        }

        if !unresolved_rooms.is_empty() {
            let my_mid = client.mid();
            for chunk in unresolved_rooms.chunks(50) {
                match client
                    .base
                    .talk()
                    .get_rooms_v2(tv!({"roomIds": chunk}))
                    .await
                {
                    Ok(res) => {
                        let rooms = res
                            .as_list()
                            .or_else(|| res["rooms"].as_list())
                            .unwrap_or_default();

                        // Cache contact names returned inline with rooms
                        {
                            let mut names = self.contact_names.write().await;
                            for room in rooms {
                                for contact in room["contacts"].as_list().unwrap_or_default() {
                                    if let Some(cmid) = non_empty_trimmed(&contact["mid"])
                                        .or_else(|| non_empty_trimmed(&contact["targetUserMid"]))
                                    {
                                        let (cname_opt, _) = extract_contact_info(contact);
                                        if let Some(cname) = cname_opt {
                                            names.insert(cmid, cname);
                                        }
                                    }
                                }
                            }
                        }

                        // Resolve any room member MIDs not yet in contact_names
                        let missing_room_members: Vec<String> = {
                            let names = self.contact_names.read().await;
                            rooms
                                .iter()
                                .flat_map(|room| {
                                    room["memberMids"].as_list().unwrap_or_default().iter()
                                })
                                .filter_map(non_empty_trimmed)
                                .filter(|mid| {
                                    my_mid.as_deref() != Some(mid.as_str())
                                        && !names.contains_key(mid)
                                })
                                .collect()
                        };
                        if !missing_room_members.is_empty() {
                            let _ = self
                                .resolve_contacts_batch(&client, &missing_room_members)
                                .await;
                        }

                        let names_snapshot = self.contact_names.read().await.clone();
                        for room in rooms {
                            let Some(mid) = non_empty_trimmed(&room["mid"]) else {
                                continue;
                            };
                            if let Some(room_name) = extract_room_display_name(
                                room,
                                my_mid.as_deref(),
                                &names_snapshot,
                            ) {
                                if let Some(chat) = by_mid.get_mut(&mid) {
                                    chat.name = room_name;
                                }
                            }
                        }
                    }
                    Err(err) => {
                        warn!(
                            "get_rooms_v2 failed while resolving {} room names: {err}",
                            chunk.len()
                        );
                    }
                }
            }
        }

        let mut chats: Vec<ChatSummary> = by_mid.into_values().collect();
        chats.sort_by(|a, b| {
            b.last_message_at
                .cmp(&a.last_message_at)
                .then_with(|| a.name.cmp(&b.name))
        });
        Ok(chats)
    }

    async fn fetch_recent_messages(
        &self,
        chat_mid: &str,
        limit: usize,
    ) -> Result<Vec<ChatMessage>> {
        let client = self.active_client().await?;
        let count = i32::try_from(limit.min(200)).unwrap_or(50);
        let raw_list = client
            .base
            .talk()
            .get_recent_messages_v2(chat_mid, count)
            .await
            .with_context(|| format!("get_recent_messages_v2 failed for {chat_mid}"))?;

        let items = raw_list.as_list().unwrap_or_default();
        let mut talk_msgs = Vec::with_capacity(items.len());
        for raw in items {
            let talk_msg = match TalkMessage::from_raw(client.clone(), raw.clone()).await {
                Ok(m) => m,
                Err(err) => {
                    warn!("Failed to decrypt message in {chat_mid}: {err}");
                    TalkMessage::new(client.clone(), raw.clone())
                }
            };
            talk_msgs.push(talk_msg);
        }

        // Collect all unresolved `u...` MIDs (senders, CHATEVENT LOC_ARGS, CONTACT without displayName)
        // before final mapping so `resolve_contacts_batch` resolves them in one shot.
        let missing_mids: Vec<String> = {
            let names = self.contact_names.read().await;
            let mut missing = Vec::new();
            for talk_msg in &talk_msgs {
                let sender_mid = talk_msg.from().id;
                if !talk_msg.is_my_message()
                    && sender_mid.starts_with('u')
                    && !names.contains_key(&sender_mid)
                {
                    missing.push(sender_mid);
                }
                match talk_msg.content_type().as_str() {
                    "CHATEVENT" => {
                        if let Ok(evt) = talk_msg.chat_event() {
                            let mut evt_mids = Vec::new();
                            collect_chatevent_mids(&evt.loc_args, &mut evt_mids);
                            for mid in evt_mids {
                                if !names.contains_key(&mid) {
                                    missing.push(mid);
                                }
                            }
                        }
                    }
                    "CONTACT" => {
                        if let Ok(contact) = talk_msg.shared_contact() {
                            if contact.display_name.trim().is_empty()
                                && contact.mid.starts_with('u')
                                && !names.contains_key(&contact.mid)
                            {
                                missing.push(contact.mid);
                            }
                        }
                    }
                    _ => {}
                }
            }
            missing
        };
        if !missing_mids.is_empty() {
            let _ = self.resolve_contacts_batch(&client, &missing_mids).await;
        }

        let mut messages = Vec::with_capacity(talk_msgs.len());
        for talk_msg in &talk_msgs {
            messages.push(self.map_talk_message(talk_msg, Some(chat_mid)).await);
        }

        messages.sort_by(|a, b| a.created_at.cmp(&b.created_at).then_with(|| a.id.cmp(&b.id)));
        Ok(messages)
    }

    async fn send_text(&self, chat_mid: &str, text: &str) -> Result<ChatMessage> {
        let client = self.active_client().await?;
        let sent = client
            .send_message(chat_mid, text)
            .await
            .with_context(|| format!("send_text failed for {chat_mid}"))?;
        let mut mapped = self.map_talk_message(&sent, Some(chat_mid)).await;
        mapped.chat_mid = chat_mid.to_string();
        mapped.is_outgoing = true;
        mapped.content = MessageContent::Text(text.to_string());
        if mapped.created_at <= 0 {
            mapped.created_at = now_ms();
        }
        Ok(mapped)
    }

    async fn send_image(&self, chat_mid: &str, file_path: &Path) -> Result<ChatMessage> {
        let client = self.active_client().await?;
        let bytes = tokio::fs::read(file_path)
            .await
            .with_context(|| format!("failed to read image file {}", file_path.display()))?;

        let mut obs_file = ObsFile::new(bytes);
        if let Some(name) = file_path.file_name().and_then(|n| n.to_str()) {
            obs_file = obs_file.name(name);
        }

        let mut opts = MediaOptions::new();
        if let Ok((w, h)) = image::image_dimensions(file_path) {
            opts = opts.size(w, h);
        }

        let sent = client
            .base
            .obs()
            .send_media(chat_mid, ObjType::Image, obs_file, opts)
            .await
            .with_context(|| format!("send_image failed for {chat_mid}"))?;

        let my_mid = client.mid().unwrap_or_default();
        match sent {
            SentMedia::E2ee(raw) => {
                let talk_msg = match TalkMessage::from_raw(client.clone(), raw.clone()).await {
                    Ok(m) => m,
                    Err(_) => TalkMessage::new(client.clone(), raw.clone()),
                };
                let mut mapped = self.map_talk_message(&talk_msg, Some(chat_mid)).await;
                let msg_id = if mapped.id.is_empty() {
                    format!("img_{}", now_ms())
                } else {
                    mapped.id.clone()
                };
                {
                    let mut raw_cache = self.raw_messages.write().await;
                    raw_cache.insert(msg_id.clone(), raw);
                }
                mapped.id = msg_id.clone();
                mapped.chat_mid = chat_mid.to_string();
                mapped.is_outgoing = true;
                mapped.is_e2ee = true;
                if mapped.created_at <= 0 {
                    mapped.created_at = now_ms();
                }
                mapped.content = MessageContent::Image {
                    message_id: msg_id,
                    local_path: Some(file_path.to_path_buf()),
                };
                Ok(mapped)
            }
            SentMedia::Plain { obj_id, .. } => {
                let msg_id = if obj_id.is_empty() {
                    format!("img_{}", now_ms())
                } else {
                    obj_id
                };
                Ok(ChatMessage {
                    id: msg_id.clone(),
                    chat_mid: chat_mid.to_string(),
                    sender_mid: my_mid,
                    sender_name: None,
                    is_outgoing: true,
                    content: MessageContent::Image {
                        message_id: msg_id,
                        local_path: Some(file_path.to_path_buf()),
                    },
                    created_at: now_ms(),
                    is_e2ee: false,
                })
            }
        }
    }

    async fn send_file(&self, chat_mid: &str, file_path: &Path) -> Result<ChatMessage> {
        let client = self.active_client().await?;
        let bytes = tokio::fs::read(file_path)
            .await
            .with_context(|| format!("failed to read file {}", file_path.display()))?;

        let file_name = file_path
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("file")
            .to_string();
        let file_size = bytes.len() as u64;

        let obs_file = ObsFile::new(bytes).name(&file_name);
        let sent = client
            .base
            .obs()
            .send_media(chat_mid, ObjType::File, obs_file, MediaOptions::default())
            .await
            .with_context(|| format!("send_file failed for {chat_mid}"))?;

        let my_mid = client.mid().unwrap_or_default();
        match sent {
            SentMedia::E2ee(raw) => {
                let talk_msg = match TalkMessage::from_raw(client.clone(), raw.clone()).await {
                    Ok(m) => m,
                    Err(_) => TalkMessage::new(client.clone(), raw.clone()),
                };
                let mut mapped = self.map_talk_message(&talk_msg, Some(chat_mid)).await;
                let msg_id = if mapped.id.is_empty() {
                    format!("file_{}", now_ms())
                } else {
                    mapped.id.clone()
                };
                {
                    let mut raw_cache = self.raw_messages.write().await;
                    raw_cache.insert(msg_id.clone(), raw);
                }
                mapped.id = msg_id.clone();
                mapped.chat_mid = chat_mid.to_string();
                mapped.is_outgoing = true;
                mapped.is_e2ee = true;
                if mapped.created_at <= 0 {
                    mapped.created_at = now_ms();
                }
                mapped.content = MessageContent::File {
                    message_id: msg_id,
                    file_name,
                    file_size,
                    local_path: Some(file_path.to_path_buf()),
                };
                Ok(mapped)
            }
            SentMedia::Plain { obj_id, .. } => {
                let msg_id = if obj_id.is_empty() {
                    format!("file_{}", now_ms())
                } else {
                    obj_id
                };
                Ok(ChatMessage {
                    id: msg_id.clone(),
                    chat_mid: chat_mid.to_string(),
                    sender_mid: my_mid,
                    sender_name: None,
                    is_outgoing: true,
                    content: MessageContent::File {
                        message_id: msg_id,
                        file_name,
                        file_size,
                        local_path: Some(file_path.to_path_buf()),
                    },
                    created_at: now_ms(),
                    is_e2ee: false,
                })
            }
        }
    }

    async fn send_sticker(
        &self,
        chat_mid: &str,
        package_id: &str,
        sticker_id: &str,
        version: &str,
        stkopt: Option<&str>,
    ) -> Result<ChatMessage> {
        let client = self.active_client().await?;
        let effective_ver = if version.trim().is_empty() {
            "100"
        } else {
            version.trim()
        };
        let mut input = MessageInput::sticker(package_id, sticker_id, effective_ver);
        if let Some(opt) = stkopt.map(str::trim).filter(|s| !s.is_empty()) {
            input = input.sticker_options(opt);
        }
        let sent = client
            .send_message(chat_mid, input)
            .await
            .with_context(|| {
                format!(
                    "send_sticker failed for {chat_mid} (pkg={package_id}, id={sticker_id}, ver={effective_ver})"
                )
            })?;
        let mut mapped = self.map_talk_message(&sent, Some(chat_mid)).await;
        if mapped.id.trim().is_empty() {
            mapped.id = format!("local-stk-{}-{sticker_id}", now_ms());
        }
        mapped.chat_mid = chat_mid.to_string();
        mapped.is_outgoing = true;
        if mapped.created_at <= 0 {
            mapped.created_at = now_ms();
        }
        mapped.content = MessageContent::Sticker {
            package_id: package_id.to_string(),
            sticker_id: sticker_id.to_string(),
            local_path: None,
        };
        Ok(mapped)
    }

    async fn fetch_owned_sticker_packs(&self) -> Result<Vec<StickerPack>> {
        let client = self.active_client().await?;
        let shop_args = tv!({
            "shopId": "stickershop",
            "offset": 0,
            "limit": 50,
            "locale": { "language": "th", "country": "TH" }
        });

        let mut merged_candidates: Vec<(String, String, String)> = Vec::new();
        let mut seen_idx: HashMap<String, usize> = HashMap::new();

        match client
            .base
            .shop()
            .get_owned_product_summaries(shop_args.clone())
            .await
        {
            Ok(val) => {
                let items = extract_shop_pack_candidates(&val);
                merge_pack_candidates(&mut merged_candidates, &mut seen_idx, items);
            }
            Err(err) => {
                debug!("ShopService::get_owned_product_summaries failed: {err}");
            }
        }

        match client.base.shop().get_purchased_products(shop_args).await {
            Ok(val) => {
                let items = extract_shop_pack_candidates(&val);
                merge_pack_candidates(&mut merged_candidates, &mut seen_idx, items);
            }
            Err(err) => {
                debug!("ShopService::get_purchased_products failed: {err}");
            }
        }

        let total = merged_candidates.len();
        let mut fetched_slots: Vec<Option<StickerPack>> = vec![None; total];
        if total > 0 {
            let sem = Arc::new(Semaphore::new(6));
            let mut join_set: JoinSet<(usize, Option<StickerPack>)> = JoinSet::new();

            for (idx, (pkg_id, fallback_title, version)) in merged_candidates.into_iter().enumerate()
            {
                let http = self.http.clone();
                let sem = Arc::clone(&sem);
                join_set.spawn(async move {
                    let Ok(_permit) = sem.acquire_owned().await else {
                        return (idx, None);
                    };
                    let url = format!(
                        "https://stickershop.line-scdn.net/stickershop/v1/product/{pkg_id}/android/productInfo.meta"
                    );
                    let resp = match http.get(&url).send().await {
                        Ok(r) => r,
                        Err(err) => {
                            debug!("Failed to fetch productInfo.meta for pack {pkg_id}: {err}");
                            return (idx, None);
                        }
                    };
                    if !resp.status().is_success() {
                        debug!(
                            "productInfo.meta HTTP {} for sticker pack {pkg_id}",
                            resp.status()
                        );
                        return (idx, None);
                    }
                    let body = match resp.text().await {
                        Ok(text) => text,
                        Err(err) => {
                            debug!("Failed to read productInfo.meta body for pack {pkg_id}: {err}");
                            return (idx, None);
                        }
                    };
                    let pack = parse_product_info_meta(&body, &pkg_id, &fallback_title, &version);
                    (idx, pack)
                });
            }

            while let Some(res) = join_set.join_next().await {
                if let Ok((idx, maybe_pack)) = res {
                    if let Some(slot) = fetched_slots.get_mut(idx) {
                        *slot = maybe_pack;
                    }
                }
            }
        }

        let mut packs: Vec<StickerPack> = Vec::new();
        let mut seen_pkg_ids: HashSet<String> = HashSet::new();
        for pack in fetched_slots.into_iter().flatten() {
            if seen_pkg_ids.insert(pack.package_id.clone()) {
                packs.push(pack);
            }
        }

        for default_pack in crate::domain::default_sticker_packs() {
            if seen_pkg_ids.insert(default_pack.package_id.clone()) {
                packs.push(default_pack);
            }
        }

        Ok(packs)
    }

    async fn download_media(&self, message_id: &str, preview: bool) -> Result<Vec<u8>> {
        let client = self.active_client().await?;
        let cached_raw = {
            let cache = self.raw_messages.read().await;
            cache.get(message_id).cloned()
        };

        if let Some(raw) = cached_raw {
            let talk_msg = TalkMessage::new(client.clone(), raw);
            match talk_msg.data(preview).await {
                Ok(bytes) if !bytes.is_empty() => {
                    return Ok(bytes);
                }
                Ok(_) => {
                    debug!(
                        "TalkMessage::data(preview={preview}) returned empty for {message_id}, falling back to OBS"
                    );
                }
                Err(err) => {
                    warn!(
                        "TalkMessage::data(preview={preview}) failed for {message_id}: {err}; trying OBS fallback"
                    );
                }
            }
        }

        let file = client
            .base
            .obs()
            .download_message_data(message_id, preview, false)
            .await
            .with_context(|| {
                format!("OBS download_message_data(preview={preview}) failed for {message_id}")
            })?;
        Ok(file.data.to_vec())
    }

    async fn start_listening(&self, event_tx: mpsc::UnboundedSender<ChatMessage>) -> Result<()> {
        let client = self.active_client().await?;
        self.stop_listening().await;

        let mut talk_rx = client.subscribe();
        let mut base_rx = client.base.subscribe();
        let handle = client.listen(ListenOptions {
            talk: true,
            square: false,
            polling: false,
        });

        {
            let mut guard = self.listen_handle.lock().await;
            *guard = Some(handle);
        }

        let raw_messages = Arc::clone(&self.raw_messages);
        let contact_names = Arc::clone(&self.contact_names);
        let session_path = self.session_path.clone();
        let client_for_msgs = client.clone();

        let msg_task = tokio::spawn(async move {
            loop {
                match talk_rx.recv().await {
                    Ok(HighLevelEvent::Message(talk_msg)) => {
                        let mut mapped = map_talk_message_with_caches(
                            &talk_msg,
                            None,
                            &raw_messages,
                            &contact_names,
                        )
                        .await;
                        if mapped.sender_name.is_none()
                            && !mapped.is_outgoing
                            && mapped.sender_mid.starts_with('u')
                        {
                            match client_for_msgs
                                .base
                                .talk()
                                .get_contact(&mapped.sender_mid)
                                .await
                            {
                                Ok(val) => {
                                    let (name_opt, _) = extract_contact_info(&val);
                                    if let Some(name) = name_opt {
                                        contact_names
                                            .write()
                                            .await
                                            .insert(mapped.sender_mid.clone(), name.clone());
                                        mapped.sender_name = Some(name);
                                    }
                                }
                                Err(err) => {
                                    debug!(
                                        "Failed to resolve incoming sender {}: {err}",
                                        mapped.sender_mid
                                    );
                                }
                            }
                        }
                        if event_tx.send(mapped).is_err() {
                            break;
                        }
                    }
                    Ok(_) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                        warn!("LINE event listener lagged by {skipped} events");
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        });

        let token_task = tokio::spawn(async move {
            loop {
                match base_rx.recv().await {
                    Ok(BaseEvent::UpdateAuthToken(new_token)) => {
                        if let Ok(storage) = PrivateFileStorage::new(&session_path) {
                            if let Err(err) = storage
                                .set(AUTH_TOKEN_KEY, StorageValue::String(new_token))
                                .await
                            {
                                warn!("Failed to persist updated LINE auth token: {err}");
                            }
                        }
                    }
                    Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        });

        {
            let mut tasks = self.forward_tasks.lock().await;
            tasks.push(msg_task);
            tasks.push(token_task);
        }

        Ok(())
    }

    async fn logout(&self) -> Result<()> {
        self.stop_listening().await;
        {
            let mut guard = self.client.write().await;
            *guard = None;
        }
        {
            let mut raw = self.raw_messages.write().await;
            raw.clear();
        }
        {
            let mut names = self.contact_names.write().await;
            names.clear();
        }
        if self.session_path.exists() {
            tokio::fs::remove_file(&self.session_path)
                .await
                .with_context(|| {
                    format!(
                        "failed to remove session file {}",
                        self.session_path.display()
                    )
                })?;
        }
        Ok(())
    }
}

async fn map_talk_message_with_caches(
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
        .unwrap_or_else(now_ms);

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
                raw_messages.write().await.insert(id.clone(), msg.raw.clone());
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
                raw_messages.write().await.insert(id.clone(), msg.raw.clone());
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
                raw_messages.write().await.insert(id.clone(), msg.raw.clone());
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
                raw_messages.write().await.insert(id.clone(), msg.raw.clone());
            }
            let (file_name, file_size) = match msg.file_info() {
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
            MessageContent::File {
                message_id: id.clone(),
                file_name,
                file_size,
                local_path: None,
            }
        }
        "LOCATION" => {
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
            MessageContent::Flex {
                alt_text,
                flex_json,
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
            Err(_) => MessageContent::Call {
                is_video: false,
                is_group: false,
                status: "NORMAL".to_string(),
                duration_ms: None,
            },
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
            MessageContent::Contact { mid, display_name }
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
    }
}

fn is_user_mid_token(token: &str) -> bool {
    let trimmed = token.trim();
    trimmed.starts_with('u')
        && trimmed.len() >= 2
        && !trimmed.chars().any(char::is_whitespace)
}

fn collect_chatevent_mids(loc_args: &[String], out: &mut Vec<String>) {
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

fn resolve_chat_event_arg(arg: &str, contact_names: &HashMap<String, String>) -> String {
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
fn format_chat_event_summary(loc_key: Option<&str>, resolved_args: &[String]) -> String {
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

fn non_empty_trimmed(val: &Value) -> Option<String> {
    val.as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Extract `(display_name, picture_path)` across all LINE contact/user response shapes:
/// - `getContactsV3` (`GetContactV3Response`: `friendDetail.user.overriddenName`, `targetProfileDetail`)
/// - `getContactsV2` (`ContactEntry`: nested `contact.displayNameOverridden`, `contact.displayName`, `contact.picturePath`)
/// - `getContacts` / `getContact` (flat `Contact`: `displayNameOverridden`, `displayName`, `picturePath`, `thumbnailUrl`)
fn extract_contact_info(raw: &Value) -> (Option<String>, Option<String>) {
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

/// Build a readable display name for an unnamed LINE multi-user Room (`r...`)
/// from its `contacts` list or `memberMids` mapped through `contact_names`,
/// excluding `my_mid`, joining up to 4 names with `", "` and appending ` (+N)` for extra members.
fn extract_room_display_name(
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

fn parse_chat_type(mid_type: &Value, chat_mid: &str) -> ChatType {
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

const MAX_DISCOVERED_STICKER_PACKS: usize = 24;

fn default_version_for_package(package_id: &str) -> &'static str {
    if matches!(package_id, "1" | "2" | "3" | "4") {
        "100"
    } else {
        "1"
    }
}

fn value_to_non_empty_id(val: &Value) -> Option<String> {
    if let Some(s) = non_empty_trimmed(val) {
        return Some(s);
    }
    val.as_i64().filter(|&n| n > 0).map(|n| n.to_string())
}

fn value_to_positive_version(val: &Value) -> Option<String> {
    if let Some(n) = val.as_i64() {
        return (n > 0).then(|| n.to_string());
    }
    if let Some(s) = non_empty_trimmed(val) {
        if let Ok(parsed) = s.parse::<i64>() {
            return (parsed > 0).then(|| parsed.to_string());
        }
        return Some(s);
    }
    None
}

fn merge_pack_candidates(
    out: &mut Vec<(String, String, String)>,
    seen: &mut HashMap<String, usize>,
    incoming: Vec<(String, String, String)>,
) {
    for (pkg_id, title, version) in incoming {
        if pkg_id.is_empty() {
            continue;
        }
        if let Some(&idx) = seen.get(&pkg_id) {
            if out[idx].1.is_empty() && !title.is_empty() {
                out[idx].1 = title;
            }
            if out[idx].2.is_empty() && !version.is_empty() {
                out[idx].2 = version;
            }
        } else if out.len() < MAX_DISCOVERED_STICKER_PACKS {
            let idx = out.len();
            seen.insert(pkg_id.clone(), idx);
            out.push((pkg_id, title, version));
        }
    }
}

/// Extract `(package_id, fallback_title, version)` tuples from `ShopService` responses:
/// - `ProductSummaryList` (`productList` or raw numeric field `"1"`),
/// - `PurchaseRecordList` (`purchaseRecords` or raw numeric `"1"` with nested `productDetail`/`"1"`).
fn extract_shop_pack_candidates(val: &Value) -> Vec<(String, String, String)> {
    let mut lists: Vec<&[Value]> = Vec::new();
    if let Some(list) = val["productList"].as_list() {
        lists.push(list);
    }
    if let Some(list) = val["purchaseRecords"].as_list() {
        lists.push(list);
    }
    if lists.is_empty() {
        if let Some(list) = val["1"].as_list() {
            lists.push(list);
        } else if let Some(list) = val.as_list() {
            lists.push(list);
        }
    }

    let mut raw_entries: Vec<(String, String, Option<String>)> = Vec::new();
    for list in lists {
        for item in list {
            let prod = if !item["productDetail"].is_null() {
                &item["productDetail"]
            } else if value_to_non_empty_id(&item["id"]).is_none()
                && value_to_non_empty_id(&item["1"]).is_none()
                && item["1"].as_struct().is_some()
            {
                &item["1"]
            } else {
                item
            };

            let Some(pkg_id) =
                value_to_non_empty_id(&prod["id"]).or_else(|| value_to_non_empty_id(&prod["1"]))
            else {
                continue;
            };
            let title = non_empty_trimmed(&prod["name"])
                .or_else(|| non_empty_trimmed(&prod["11"]))
                .unwrap_or_default();
            let explicit_version = value_to_positive_version(&prod["latestVersion"])
                .or_else(|| value_to_positive_version(&prod["21"]))
                .or_else(|| value_to_positive_version(&prod["version"]))
                .or_else(|| value_to_positive_version(&prod["23"]));

            raw_entries.push((pkg_id, title, explicit_version));
        }
    }

    let mut out: Vec<(String, String, Option<String>)> = Vec::new();
    let mut seen: HashMap<String, usize> = HashMap::new();
    for (pkg_id, title, ver) in raw_entries {
        if let Some(&idx) = seen.get(&pkg_id) {
            if out[idx].1.is_empty() && !title.is_empty() {
                out[idx].1 = title;
            }
            if out[idx].2.is_none() && ver.is_some() {
                out[idx].2 = ver;
            }
        } else if out.len() < MAX_DISCOVERED_STICKER_PACKS {
            let idx = out.len();
            seen.insert(pkg_id.clone(), idx);
            out.push((pkg_id, title, ver));
        }
    }

    out.into_iter()
        .map(|(pkg_id, title, ver)| {
            let resolved_ver =
                ver.unwrap_or_else(|| default_version_for_package(&pkg_id).to_string());
            (pkg_id, title, resolved_ver)
        })
        .collect()
}

/// Parse LINE CDN `productInfo.meta` JSON into a [`StickerPack`].
fn parse_product_info_meta(
    json: &str,
    package_id: &str,
    fallback_title: &str,
    version: &str,
) -> Option<StickerPack> {
    let root: serde_json::Value = serde_json::from_str(json).ok()?;
    let stickers_arr = root.get("stickers")?.as_array()?;
    let mut sticker_ids: Vec<String> = Vec::with_capacity(stickers_arr.len());
    for entry in stickers_arr {
        let id_val = entry.get("id")?;
        let id_str = if let Some(n) = id_val.as_u64() {
            n.to_string()
        } else if let Some(n) = id_val.as_i64().filter(|&v| v > 0) {
            n.to_string()
        } else if let Some(s) = id_val.as_str().map(str::trim).filter(|s| !s.is_empty()) {
            s.to_string()
        } else {
            continue;
        };
        if !id_str.is_empty() {
            sticker_ids.push(id_str);
        }
    }
    if sticker_ids.is_empty() {
        return None;
    }

    let title_from_meta = match root.get("title") {
        Some(serde_json::Value::Object(map)) => map
            .get("th")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                map.get("en")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            })
            .or_else(|| {
                map.values()
                    .filter_map(|v| v.as_str())
                    .map(str::trim)
                    .find(|s| !s.is_empty())
            })
            .map(str::to_string),
        Some(serde_json::Value::String(s)) => {
            let trimmed = s.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        }
        _ => None,
    };

    let title = title_from_meta
        .or_else(|| {
            let trimmed = fallback_title.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        })
        .unwrap_or_else(|| format!("แพ็กเกจ #{package_id}"));

    let stkopt = match root
        .get("stickerResourceType")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_ascii_uppercase())
        .as_deref()
    {
        Some("ANIMATION_SOUND" | "SOUND_ANIMATION") => Some("AS".to_string()),
        Some("ANIMATION") => Some("A".to_string()),
        Some("SOUND") => Some("S".to_string()),
        Some("POPUP_SOUND") => Some("PS".to_string()),
        Some("POPUP") => Some("P".to_string()),
        Some("NAME_TEXT") => Some("T".to_string()),
        Some("PER_STICKER_TEXT") => Some("CT".to_string()),
        Some("STATIC") => None,
        _ => {
            let has_anim = root
                .get("hasAnimation")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let has_sound = root
                .get("hasSound")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            match (has_anim, has_sound) {
                (true, true) => Some("AS".to_string()),
                (true, false) => Some("A".to_string()),
                (false, true) => Some("S".to_string()),
                (false, false) => None,
            }
        }
    };

    let effective_version = if version.trim().is_empty() {
        default_version_for_package(package_id).to_string()
    } else {
        version.trim().to_string()
    };

    Some(StickerPack {
        package_id: package_id.to_string(),
        title,
        version: effective_version,
        stkopt,
        sticker_ids,
    })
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
    async fn private_file_storage_enforces_0600_on_every_mutation() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let session_path = tmp.path().join("data").join("session.json");
        let storage = PrivateFileStorage::new(&session_path)?;

        let assert_mode = |p: &Path| -> Result<()> {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = std::fs::metadata(p)?.permissions().mode() & 0o777;
                assert_eq!(mode, 0o600);
            }
            let _ = p;
            Ok(())
        };

        assert_mode(&session_path)?;
        storage
            .set(AUTH_TOKEN_KEY, StorageValue::String("tok_123".to_string()))
            .await?;
        assert_mode(&session_path)?;
        assert_eq!(
            storage.get_string(AUTH_TOKEN_KEY).await?.as_deref(),
            Some("tok_123")
        );

        storage.delete(AUTH_TOKEN_KEY).await?;
        assert_mode(&session_path)?;
        assert!(storage.get(AUTH_TOKEN_KEY).await?.is_none());

        storage.clear().await?;
        assert_mode(&session_path)?;
        Ok(())
    }

    #[test]
    fn parse_chat_type_handles_strings_ints_and_mid_prefixes() {
        assert_eq!(parse_chat_type(&Value::from("GROUP"), "u1"), ChatType::Group);
        assert_eq!(parse_chat_type(&Value::from("ROOM"), "u1"), ChatType::Room);
        assert_eq!(parse_chat_type(&Value::from(2_i64), "u1"), ChatType::Group);
        assert_eq!(parse_chat_type(&Value::from(1_i64), "u1"), ChatType::Room);
        assert_eq!(parse_chat_type(&Value::Null, "c123"), ChatType::Group);
        assert_eq!(parse_chat_type(&Value::Null, "r123"), ChatType::Room);
        assert_eq!(parse_chat_type(&Value::Null, "u123"), ChatType::User);
    }

    #[test]
    fn extract_contact_info_handles_v3_v2_and_flat_contact_shapes() {
        // (a) V3 GetContactV3Response with overriddenName and targetProfileDetail
        let v3_with_override = tv!({
            "targetUserMid": "u111",
            "friendDetail": { "user": { "overriddenName": "  พี่สมชาย  " } },
            "targetProfileDetail": {
                "profileName": "Somchai",
                "picturePath": "/0h_v3_pic"
            }
        });
        assert_eq!(
            extract_contact_info(&v3_with_override),
            (
                Some("พี่สมชาย".to_string()),
                Some("/0h_v3_pic".to_string())
            )
        );

        let v3_without_override = tv!({
            "targetUserMid": "u112",
            "friendDetail": { "user": { "overriddenName": "   " } },
            "targetProfileDetail": {
                "profileName": "Alice V3",
                "picturePath": "/0h_alice"
            }
        });
        assert_eq!(
            extract_contact_info(&v3_without_override),
            (
                Some("Alice V3".to_string()),
                Some("/0h_alice".to_string())
            )
        );

        // (b) V2 ContactEntry with nested `contact`
        let v2_entry_overridden = tv!({
            "targetUserMid": "u222",
            "userStatus": "NORMAL",
            "contact": {
                "mid": "u222",
                "displayName": "Bob Original",
                "displayNameOverridden": "บ็อบ เพื่อนสนิท",
                "picturePath": "/0h_v2_pic",
                "thumbnailUrl": "https://cdn.example/thumb.jpg"
            }
        });
        assert_eq!(
            extract_contact_info(&v2_entry_overridden),
            (
                Some("บ็อบ เพื่อนสนิท".to_string()),
                Some("/0h_v2_pic".to_string())
            )
        );

        let v2_entry_default = tv!({
            "targetUserMid": "u223",
            "contact": {
                "mid": "u223",
                "displayName": "Charlie V2",
                "displayNameOverridden": "",
                "thumbnailUrl": "https://cdn.example/charlie.jpg"
            }
        });
        assert_eq!(
            extract_contact_info(&v2_entry_default),
            (
                Some("Charlie V2".to_string()),
                Some("https://cdn.example/charlie.jpg".to_string())
            )
        );

        // (c) Flat Contact from getContacts / getContact
        let flat_contact = tv!({
            "mid": "u333",
            "displayName": "Official Account",
            "displayNameOverridden": "",
            "picturePath": "/0h_oa_pic"
        });
        assert_eq!(
            extract_contact_info(&flat_contact),
            (
                Some("Official Account".to_string()),
                Some("/0h_oa_pic".to_string())
            )
        );

        let flat_overridden = tv!({
            "mid": "u334",
            "displayName": "Raw Name",
            "displayNameOverridden": "Custom Flat",
            "thumbnailUrl": "https://cdn.example/flat.jpg"
        });
        assert_eq!(
            extract_contact_info(&flat_overridden),
            (
                Some("Custom Flat".to_string()),
                Some("https://cdn.example/flat.jpg".to_string())
            )
        );
    }

    #[test]
    fn extract_room_display_name_formats_contacts_member_mids_and_truncates() {
        let mut contact_names = HashMap::new();
        contact_names.insert("u_me".to_string(), "Me".to_string());
        contact_names.insert("u1".to_string(), "Alice".to_string());
        contact_names.insert("u2".to_string(), "สมชาย".to_string());
        contact_names.insert("u3".to_string(), "Charlie".to_string());
        contact_names.insert("u4".to_string(), "Dana".to_string());
        contact_names.insert("u5".to_string(), "Eve".to_string());
        contact_names.insert("u6".to_string(), "Frank".to_string());

        // From inline `contacts`, excluding `my_mid`
        let room_with_contacts = tv!({
            "mid": "r100",
            "contacts": [
                { "mid": "u_me", "displayName": "Me" },
                { "mid": "u1", "displayName": "Alice" },
                { "mid": "u2", "displayName": "Somchai", "displayNameOverridden": "สมชาย" }
            ]
        });
        assert_eq!(
            extract_room_display_name(&room_with_contacts, Some("u_me"), &contact_names).as_deref(),
            Some("Alice, สมชาย")
        );

        // Fallback to `memberMids` with >4 members truncation
        let room_with_many_members = tv!({
            "mid": "r200",
            "memberMids": ["u_me", "u1", "u2", "u3", "u4", "u5", "u6"]
        });
        assert_eq!(
            extract_room_display_name(&room_with_many_members, Some("u_me"), &contact_names)
                .as_deref(),
            Some("Alice, สมชาย, Charlie, Dana (+2)")
        );

        // Empty or only self returns None
        let room_only_self = tv!({
            "mid": "r300",
            "memberMids": ["u_me"]
        });
        assert_eq!(
            extract_room_display_name(&room_only_self, Some("u_me"), &contact_names),
            None
        );
    }

    #[test]
    fn format_chat_event_summary_maps_known_keys_and_fallbacks() {
        let s = |v: &str| v.to_string();

        assert_eq!(
            format_chat_event_summary(Some("C_MI"), &[s("สมชาย"), s("นีน่า")]),
            "สมชาย เชิญ นีน่า เข้ากลุ่ม"
        );
        assert_eq!(
            format_chat_event_summary(Some("B_MI"), &[s("นีน่า")]),
            "นีน่า เข้าร่วมกลุ่ม"
        );
        assert_eq!(
            format_chat_event_summary(Some("C_MI"), &[]),
            "มีการเชิญสมาชิกเข้ากลุ่ม"
        );
        assert_eq!(
            format_chat_event_summary(Some("C_MJ"), &[s("มิ้นท์")]),
            "มิ้นท์ เข้าร่วมกลุ่ม"
        );
        assert_eq!(
            format_chat_event_summary(Some("B_MJ"), &[]),
            "มีสมาชิกเข้าร่วมกลุ่ม"
        );
        assert_eq!(
            format_chat_event_summary(Some("C_ML"), &[s("บ็อบ")]),
            "บ็อบ ออกจากกลุ่ม"
        );
        assert_eq!(
            format_chat_event_summary(Some("B_ML"), &[]),
            "มีสมาชิกออกจากกลุ่ม"
        );
        assert_eq!(
            format_chat_event_summary(Some("C_MK"), &[s("สมชาย"), s("บ็อบ")]),
            "สมชาย ลบ บ็อบ ออกจากกลุ่ม"
        );
        assert_eq!(
            format_chat_event_summary(Some("B_MK"), &[s("สมชาย")]),
            "มีการลบสมาชิกออกจากกลุ่ม"
        );
        assert_eq!(
            format_chat_event_summary(Some("C_MC"), &[s("สมชาย"), s("เอ")]),
            "สมชาย ยกเลิกคำเชิญ เอ"
        );
        assert_eq!(
            format_chat_event_summary(Some("B_MC"), &[]),
            "มีการยกเลิกคำเชิญ"
        );
        assert_eq!(
            format_chat_event_summary(Some("C_MR"), &[s("สมชาย"), s("Rust Thailand")]),
            "สมชาย เปลี่ยนชื่อกลุ่มเป็น \"Rust Thailand\""
        );
        assert_eq!(
            format_chat_event_summary(Some("B_MR"), &[]),
            "มีการเปลี่ยนชื่อกลุ่ม"
        );
        assert_eq!(
            format_chat_event_summary(Some("C_GI"), &[s("มิ้นท์")]),
            "มิ้นท์ เปลี่ยนรูปโปรไฟล์กลุ่ม"
        );
        assert_eq!(
            format_chat_event_summary(Some("B_GI"), &[]),
            "มีการเปลี่ยนรูปโปรไฟล์กลุ่ม"
        );
        assert_eq!(
            format_chat_event_summary(Some("C_PN"), &[s("สมชาย")]),
            "สมชาย ปักหมุดข้อความ"
        );
        assert_eq!(
            format_chat_event_summary(Some("C_PN"), &[]),
            "มีการปักหมุดข้อความ"
        );
        assert_eq!(
            format_chat_event_summary(Some("C_PD"), &[s("สมชาย")]),
            "สมชาย ยกเลิกปักหมุดข้อความ"
        );
        assert_eq!(
            format_chat_event_summary(Some("C_PD"), &[]),
            "มีการยกเลิกปักหมุดข้อความ"
        );
        assert_eq!(
            format_chat_event_summary(Some("UNKNOWN_KEY"), &[s("สมชาย"), s("รายการ")]),
            "เหตุการณ์ในแชท: สมชาย, รายการ"
        );
        assert_eq!(
            format_chat_event_summary(Some("UNKNOWN_KEY"), &[]),
            "เหตุการณ์ในแชท (UNKNOWN_KEY)"
        );
        assert_eq!(
            format_chat_event_summary(None, &[]),
            "เหตุการณ์ในแชท (SYSTEM)"
        );

        let mut names = HashMap::new();
        names.insert("u1".to_string(), "สมชาย".to_string());
        names.insert("u2".to_string(), "นีน่า".to_string());
        assert_eq!(resolve_chat_event_arg("u1", &names), "สมชาย");
        assert_eq!(resolve_chat_event_arg("u1,u2", &names), "สมชาย, นีน่า");
        assert_eq!(resolve_chat_event_arg("Rust Group", &names), "Rust Group");
    }

    #[test]
    fn extract_shop_pack_candidates_handles_named_numeric_and_purchase_records() {
        // 1. Named ProductSummaryList
        let named_summary = tv!({
            "productList": [
                { "id": "1001", "name": "My Cute Pack", "latestVersion": 3 },
                { "id": "2", "name": "Brown & Cony", "latestVersion": 0 },
                { "id": "1001", "name": "Duplicate Pack", "latestVersion": 9 }
            ]
        });
        assert_eq!(
            extract_shop_pack_candidates(&named_summary),
            vec![
                ("1001".to_string(), "My Cute Pack".to_string(), "3".to_string()),
                ("2".to_string(), "Brown & Cony".to_string(), "100".to_string()),
            ]
        );

        // 2. Raw numeric YN0_Ob1_N0 / ProductSummaryList
        let numeric_summary = tv!({
            "1": [
                { "1": "2002", "11": "Numeric Pack", "21": 5 },
                { "1": "3003", "11": "Fallback Ver", "23": 2 },
                { "1": "4004", "11": "" }
            ]
        });
        assert_eq!(
            extract_shop_pack_candidates(&numeric_summary),
            vec![
                ("2002".to_string(), "Numeric Pack".to_string(), "5".to_string()),
                ("3003".to_string(), "Fallback Ver".to_string(), "2".to_string()),
                ("4004".to_string(), "".to_string(), "1".to_string()),
            ]
        );

        // 3. PurchaseRecordList (named & raw numeric)
        let named_purchases = tv!({
            "purchaseRecords": [
                {
                    "productDetail": {
                        "id": "5005",
                        "name": "Purchased Pack",
                        "version": 4
                    }
                }
            ]
        });
        assert_eq!(
            extract_shop_pack_candidates(&named_purchases),
            vec![("5005".to_string(), "Purchased Pack".to_string(), "4".to_string())]
        );

        let numeric_purchases = tv!({
            "1": [
                {
                    "1": {
                        "1": "6006",
                        "11": "Raw Purchased",
                        "21": 7
                    }
                }
            ]
        });
        assert_eq!(
            extract_shop_pack_candidates(&numeric_purchases),
            vec![("6006".to_string(), "Raw Purchased".to_string(), "7".to_string())]
        );
    }

    #[test]
    fn parse_product_info_meta_parses_static_animated_thai_and_rejects_empty() {
        // Static pack with Thai title preference and mixed int/string sticker IDs
        let static_json = r#"{
            "packageId": 1,
            "title": { "en": "Moon & James", "th": "มูนและเจมส์" },
            "stickers": [{ "id": 1 }, { "id": "2" }],
            "hasAnimation": false,
            "hasSound": false
        }"#;
        let static_pack = parse_product_info_meta(static_json, "1", "Fallback", "100")
            .expect("should parse valid static pack");
        assert_eq!(static_pack.package_id, "1");
        assert_eq!(static_pack.title, "มูนและเจมส์");
        assert_eq!(static_pack.version, "100");
        assert_eq!(static_pack.stkopt, None);
        assert_eq!(static_pack.sticker_ids, vec!["1", "2"]);

        // Animated + sound pack via stickerResourceType
        let anim_sound_json = r#"{
            "title": { "en": "Dancing Brown" },
            "stickers": [{ "id": 9001 }, { "id": 9002 }],
            "stickerResourceType": "ANIMATION_SOUND"
        }"#;
        let anim_pack = parse_product_info_meta(anim_sound_json, "99", "Shop Name", "2")
            .expect("should parse animated sound pack");
        assert_eq!(anim_pack.title, "Dancing Brown");
        assert_eq!(anim_pack.version, "2");
        assert_eq!(anim_pack.stkopt.as_deref(), Some("AS"));
        assert_eq!(anim_pack.sticker_ids, vec!["9001", "9002"]);

        // Fallback booleans when stickerResourceType is absent
        let bool_anim_json = r#"{
            "title": {},
            "stickers": [{ "id": 777 }],
            "hasAnimation": true,
            "hasSound": false
        }"#;
        let bool_pack = parse_product_info_meta(bool_anim_json, "77", "Shop Fallback", "")
            .expect("should parse boolean animation pack");
        assert_eq!(bool_pack.title, "Shop Fallback");
        assert_eq!(bool_pack.version, "1");
        assert_eq!(bool_pack.stkopt.as_deref(), Some("A"));

        // Empty stickers returns None
        let empty_json = r#"{ "title": { "en": "Empty" }, "stickers": [] }"#;
        assert!(parse_product_info_meta(empty_json, "55", "Empty", "1").is_none());
    }
}
