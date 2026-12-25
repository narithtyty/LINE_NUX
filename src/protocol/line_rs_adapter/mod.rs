mod mapper;
mod stickers;

use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, Context, Result};
use async_trait::async_trait;
use line_rs::base::ClientEvent as BaseEvent;
use line_rs::client::{
    ClientEvent as HighLevelEvent, Decoration, InitOptions, ListenHandle, ListenOptions,
    MessageInput, SentMedia, TalkEvent, TalkMessage,
};
use line_rs::obs::{MediaOptions, ObjType, ObsFile};
use line_rs::service::talk::{GetChatsOptions, MessageBoxQuery};
use line_rs::storage::{Storage, StorageValue};
use line_rs::{tv, Client, Device, Value};
use tokio::sync::{mpsc, Mutex, RwLock, Semaphore};
use tokio::task::{JoinHandle, JoinSet};
use tracing::{debug, warn};

use crate::config::set_private_permissions;
use crate::domain::{
    ChatAnnouncement, ChatMessage, ChatSummary, ChatType, ConnectionState, MessageContent,
    ReactionKind, ReadReceipt, StickerPack, TextMentionSpan,
};
use crate::media::{avatar_cdn_url, is_allowed_line_cdn_url};
use crate::protocol::{ChatSyncReport, LineBackend, LoginProfile, ProtocolEvent};

pub use mapper::reconnect_backoff_secs;
use mapper::{
    chunk_contact_mids, collect_chatevent_mids, extract_contact_flags, extract_contact_info,
    extract_room_display_name, map_line_reaction, map_talk_message_with_caches, non_empty_trimmed,
    parse_announcements_response, parse_chat_type, parse_read_range_response, ResolvedContact,
};
use stickers::{
    extract_shop_pack_candidates, is_valid_package_id, merge_pack_candidates,
    parse_product_info_meta,
};

const AUTH_TOKEN_KEY: &str = "line_nux_auth_token";
const MAX_THRIFT_DECODE_DEPTH: usize = 64;
pub(super) const MAX_RAW_MESSAGES_CACHE: usize = 512;
const MAX_MESSAGE_BOX_PAGES: usize = 10;
const MAX_IMAGE_UPLOAD_BYTES: u64 = 50 * 1024 * 1024;
const MAX_FILE_UPLOAD_BYTES: u64 = 256 * 1024 * 1024;
const MAX_STICKER_META_BYTES: usize = 4 * 1024 * 1024;

static SYNTHETIC_MSG_SEQ: AtomicU64 = AtomicU64::new(1);

fn next_synthetic_id(prefix: &str) -> String {
    let seq = SYNTHETIC_MSG_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{prefix}_{}_{seq}", now_ms())
}

pub(super) fn cache_raw_message_locked(cache: &mut HashMap<String, Value>, id: String, raw: Value) {
    if id.is_empty() {
        return;
    }
    if !cache.contains_key(&id) && cache.len() >= MAX_RAW_MESSAGES_CACHE {
        // Evict the smallest key(s) (oldest snowflake IDs) to keep memory strictly bounded;
        // SQLite `media_raw_cache` persists entries and re-hydrates on demand.
        let remove_count = cache.len().saturating_sub(MAX_RAW_MESSAGES_CACHE - 1);
        let mut keys: Vec<String> = cache.keys().cloned().collect();
        keys.sort_unstable();
        for old_key in keys.into_iter().take(remove_count) {
            cache.remove(&old_key);
        }
    }
    cache.insert(id, raw);
}

fn bytes_to_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn hex_to_bytes(hex: &str) -> Result<Vec<u8>> {
    if !hex.len().is_multiple_of(2) {
        return Err(anyhow!("invalid hex length: {}", hex.len()));
    }
    let mut out = Vec::with_capacity(hex.len() / 2);
    let raw = hex.as_bytes();
    for pair in raw.as_chunks::<2>().0 {
        let hi = decode_hex_nibble(pair[0])?;
        let lo = decode_hex_nibble(pair[1])?;
        out.push((hi << 4) | lo);
    }
    Ok(out)
}

fn decode_hex_nibble(b: u8) -> Result<u8> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => Err(anyhow!("invalid hex byte: {b}")),
    }
}

pub(crate) fn encode_thrift_value(value: &Value) -> serde_json::Value {
    match value {
        Value::Null => serde_json::json!({ "t": "null" }),
        Value::Bool(b) => serde_json::json!({ "t": "bool", "v": b }),
        Value::Int(i) => serde_json::json!({ "t": "int", "v": i }),
        Value::Double(d) => {
            if d.is_finite() {
                serde_json::json!({ "t": "double", "v": d })
            } else if d.is_nan() {
                serde_json::json!({ "t": "double", "v": "NaN" })
            } else if d.is_sign_positive() {
                serde_json::json!({ "t": "double", "v": "Infinity" })
            } else {
                serde_json::json!({ "t": "double", "v": "-Infinity" })
            }
        }
        Value::String(s) => serde_json::json!({ "t": "str", "v": s }),
        Value::Binary(bytes) => serde_json::json!({ "t": "bin", "v": bytes_to_hex(bytes) }),
        Value::List(items) => {
            let arr: Vec<serde_json::Value> = items.iter().map(encode_thrift_value).collect();
            serde_json::json!({ "t": "list", "v": arr })
        }
        Value::Map(entries) => {
            let arr: Vec<serde_json::Value> = entries
                .iter()
                .map(|(k, v)| serde_json::json!([encode_thrift_value(k), encode_thrift_value(v)]))
                .collect();
            serde_json::json!({ "t": "map", "v": arr })
        }
        Value::Struct(fields) => {
            let mut obj = serde_json::Map::with_capacity(fields.len());
            for (k, v) in fields {
                obj.insert(k.clone(), encode_thrift_value(v));
            }
            serde_json::json!({ "t": "struct", "v": obj })
        }
    }
}

pub(crate) fn decode_thrift_value(json: &serde_json::Value) -> Result<Value> {
    decode_thrift_value_depth(json, 0)
}

fn decode_thrift_value_depth(json: &serde_json::Value, depth: usize) -> Result<Value> {
    if depth > MAX_THRIFT_DECODE_DEPTH {
        return Err(anyhow!(
            "Thrift Value nesting depth exceeds limit ({MAX_THRIFT_DECODE_DEPTH})"
        ));
    }
    let obj = json
        .as_object()
        .ok_or_else(|| anyhow!("expected tagged JSON object for Thrift Value"))?;
    let tag = obj
        .get("t")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow!("missing 't' type tag in Thrift Value JSON"))?;
    match tag {
        "null" => Ok(Value::Null),
        "bool" => Ok(Value::Bool(
            obj.get("v")
                .and_then(|v| v.as_bool())
                .ok_or_else(|| anyhow!("invalid bool value"))?,
        )),
        "int" => Ok(Value::Int(
            obj.get("v")
                .and_then(|v| v.as_i64())
                .ok_or_else(|| anyhow!("invalid int value"))?,
        )),
        "double" => {
            let val = obj
                .get("v")
                .ok_or_else(|| anyhow!("missing double value"))?;
            let parsed = if let Some(n) = val.as_f64() {
                n
            } else if let Some(s) = val.as_str() {
                match s {
                    "NaN" => f64::NAN,
                    "Infinity" => f64::INFINITY,
                    "-Infinity" => f64::NEG_INFINITY,
                    _ => return Err(anyhow!("invalid non-finite double tag: {s}")),
                }
            } else {
                return Err(anyhow!("invalid double value"));
            };
            Ok(Value::Double(parsed))
        }
        "str" => Ok(Value::String(
            obj.get("v")
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow!("invalid str value"))?
                .to_string(),
        )),
        "bin" => {
            let hex = obj
                .get("v")
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow!("invalid bin hex value"))?;
            Ok(Value::Binary(hex_to_bytes(hex)?))
        }
        "list" => {
            let arr = obj
                .get("v")
                .and_then(|v| v.as_array())
                .ok_or_else(|| anyhow!("invalid list value"))?;
            let mut items = Vec::with_capacity(arr.len());
            for item in arr {
                items.push(decode_thrift_value_depth(item, depth + 1)?);
            }
            Ok(Value::List(items))
        }
        "map" => {
            let arr = obj
                .get("v")
                .and_then(|v| v.as_array())
                .ok_or_else(|| anyhow!("invalid map value"))?;
            let mut entries = Vec::with_capacity(arr.len());
            for pair in arr {
                let pair_arr = pair
                    .as_array()
                    .ok_or_else(|| anyhow!("invalid map entry pair"))?;
                if pair_arr.len() != 2 {
                    return Err(anyhow!("map entry pair must have length 2"));
                }
                entries.push((
                    decode_thrift_value_depth(&pair_arr[0], depth + 1)?,
                    decode_thrift_value_depth(&pair_arr[1], depth + 1)?,
                ));
            }
            Ok(Value::Map(entries))
        }
        "struct" => {
            let fields = obj
                .get("v")
                .and_then(|v| v.as_object())
                .ok_or_else(|| anyhow!("invalid struct value"))?;
            let mut out = Value::object();
            for (k, v) in fields {
                out.insert(k.clone(), decode_thrift_value_depth(v, depth + 1)?);
            }
            Ok(out)
        }
        other => Err(anyhow!("unknown Thrift Value tag: {other}")),
    }
}

static SESSION_TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Coordinated, atomic JSON file storage that enforces `0o700` parent directory and
/// `0o600` file permissions on Unix from temp-file creation through atomic rename
/// (zero TOCTOU permission window, zero concurrent temp-file collision).
#[derive(Clone)]
pub struct PrivateFileStorage {
    path: PathBuf,
    lock: Arc<Mutex<()>>,
}

impl PrivateFileStorage {
    /// Create a cloneable handle for `path` without touching the filesystem yet.
    pub fn for_path(path: PathBuf) -> Self {
        Self {
            path,
            lock: Arc::new(Mutex::new(())),
        }
    }

    /// Open or create the session storage file at `path` and lock down permissions to `0o600`.
    pub fn new(path: impl AsRef<Path>) -> line_rs::Result<Self> {
        let storage = Self::for_path(path.as_ref().to_path_buf());
        storage.ensure_initialized_sync()?;
        Ok(storage)
    }

    fn ensure_initialized_sync(&self) -> line_rs::Result<()> {
        ensure_private_parent(&self.path)?;
        if !self.path.exists() {
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            match opts.open(&self.path) {
                Ok(mut f) => {
                    f.write_all(b"{}")?;
                    f.sync_all()?;
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e.into()),
            }
        }
        enforce_private(&self.path)?;
        Ok(())
    }

    async fn read_locked(&self) -> line_rs::Result<serde_json::Map<String, StorageValue>> {
        let text = match tokio::fs::read_to_string(&self.path).await {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(e.into()),
        };
        if text.trim().is_empty() {
            return Ok(Default::default());
        }
        Ok(serde_json::from_str(&text)?)
    }

    async fn write_locked(&self, data: &serde_json::Map<String, StorageValue>) -> line_rs::Result<()> {
        let bytes = serde_json::to_vec(data)?;
        let path = self.path.clone();
        tokio::task::spawn_blocking(move || write_private_atomic_sync(&path, &bytes))
            .await
            .map_err(|err| line_rs::Error::Internal {
                kind: "StorageJoin".to_string(),
                message: err.to_string(),
            })?
    }

    /// Remove the backing session file while holding the storage mutex so no
    /// concurrent writer can race with logout deletion.
    pub async fn remove_file(&self) -> Result<()> {
        let _guard = self.lock.lock().await;
        match tokio::fs::remove_file(&self.path).await {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e).with_context(|| {
                format!("failed to remove session file {}", self.path.display())
            }),
        }
    }
}

fn ensure_private_parent(path: &Path) -> line_rs::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))?;
            }
        }
    }
    Ok(())
}

fn write_private_atomic_sync(path: &Path, bytes: &[u8]) -> line_rs::Result<()> {
    ensure_private_parent(path)?;
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "session.json".to_string());
    let seq = SESSION_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(".{file_name}.{}.{seq}.tmp", std::process::id()));

    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }

    let res = (|| -> line_rs::Result<()> {
        let mut file = opts.open(&tmp_path)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp_path, path)?;
        enforce_private(path)?;
        Ok(())
    })();

    if res.is_err() {
        let _ = std::fs::remove_file(&tmp_path);
    }
    res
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
        let _guard = self.lock.lock().await;
        let mut data = self.read_locked().await?;
        data.insert(key.to_string(), value);
        self.write_locked(&data).await
    }

    async fn get(&self, key: &str) -> line_rs::Result<Option<StorageValue>> {
        let _guard = self.lock.lock().await;
        Ok(self.read_locked().await?.remove(key))
    }

    async fn delete(&self, key: &str) -> line_rs::Result<()> {
        let _guard = self.lock.lock().await;
        let mut data = self.read_locked().await?;
        data.remove(key);
        self.write_locked(&data).await
    }

    async fn clear(&self) -> line_rs::Result<()> {
        let _guard = self.lock.lock().await;
        self.write_locked(&Default::default()).await
    }

    async fn get_all(&self) -> line_rs::Result<serde_json::Map<String, StorageValue>> {
        let _guard = self.lock.lock().await;
        self.read_locked().await
    }
}

fn validate_resolved_mid(primary: Option<&str>, fallback: Option<String>) -> Result<String> {
    let pick = |raw: &str| {
        let trimmed = raw.trim();
        (!trimmed.is_empty() && trimmed != "unknown_mid").then(|| trimmed.to_string())
    };
    primary
        .and_then(pick)
        .or_else(|| fallback.as_deref().and_then(pick))
        .ok_or_else(|| anyhow!("ไม่สามารถระบุรหัสบัญชี LINE (MID) ที่ถูกต้องได้"))
}

/// Real LINE protocol adapter backed by `line-rs`.
pub struct LineRsAdapter {
    session_path: PathBuf,
    session_storage: PrivateFileStorage,
    http: reqwest::Client,
    client: Arc<RwLock<Option<Client>>>,
    my_mid: Arc<RwLock<Option<String>>>,
    listen_lock: Arc<Mutex<()>>,
    listen_handle: Arc<Mutex<Option<ListenHandle>>>,
    forward_tasks: Arc<Mutex<Vec<JoinHandle<()>>>>,
    listener_cancel: Arc<Mutex<Arc<AtomicBool>>>,
    raw_messages: Arc<RwLock<HashMap<String, Value>>>,
    contact_names: Arc<RwLock<HashMap<String, String>>>,
}

impl LineRsAdapter {
    pub fn new(session_path: PathBuf) -> Self {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::custom(|attempt| {
                if attempt.previous().len() >= 3 {
                    attempt.error("too many redirects")
                } else if is_allowed_line_cdn_url(attempt.url()) {
                    attempt.follow()
                } else {
                    attempt.error("blocked unsafe redirect")
                }
            }))
            .build()
            .unwrap_or_else(|err| {
                warn!("Failed to build configured HTTP client for LineRsAdapter: {err}");
                reqwest::Client::new()
            });
        let session_storage = PrivateFileStorage::for_path(session_path.clone());
        Self {
            session_path,
            session_storage,
            http,
            client: Arc::new(RwLock::new(None)),
            my_mid: Arc::new(RwLock::new(None)),
            listen_lock: Arc::new(Mutex::new(())),
            listen_handle: Arc::new(Mutex::new(None)),
            forward_tasks: Arc::new(Mutex::new(Vec::new())),
            listener_cancel: Arc::new(Mutex::new(Arc::new(AtomicBool::new(false)))),
            raw_messages: Arc::new(RwLock::new(HashMap::new())),
            contact_names: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    async fn resolve_sender_mid(&self, client: &Client) -> String {
        if let Some(mid) = client.mid().filter(|m| !m.trim().is_empty()) {
            return mid;
        }
        self.my_mid.read().await.clone().unwrap_or_default()
    }

    async fn active_client(&self) -> Result<Client> {
        let guard = self.client.read().await;
        guard
            .clone()
            .ok_or_else(|| anyhow!("LINE client is not logged in"))
    }

    fn build_init_options(&self) -> Result<InitOptions> {
        self.session_storage
            .ensure_initialized_sync()
            .with_context(|| {
                format!(
                    "failed to initialize private session storage at {}",
                    self.session_path.display()
                )
            })?;
        Ok(InitOptions::new(Device::DesktopWin)
            .device_name("LINE_NUX Ubuntu")
            .storage(self.session_storage.clone()))
    }

    async fn persist_auth_token(&self, token: &str) -> Result<()> {
        self.session_storage
            .set(AUTH_TOKEN_KEY, StorageValue::String(token.to_string()))
            .await
            .context("failed to persist auth token")?;
        Ok(())
    }

    async fn resolve_profile(client: &Client) -> Result<LoginProfile> {
        match client.get_my_profile().await {
            Ok(profile) => {
                let my_mid = validate_resolved_mid(profile["mid"].as_str(), client.mid())?;
                let display_name = profile["displayName"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| "LINE User".to_string());
                Ok(LoginProfile {
                    my_mid,
                    display_name,
                })
            }
            Err(err) => {
                warn!("get_my_profile failed, falling back to client.mid(): {err}");
                let my_mid = validate_resolved_mid(None, client.mid())
                    .with_context(|| format!("get_my_profile failed: {err}"))?;
                Ok(LoginProfile {
                    my_mid,
                    display_name: "LINE User".to_string(),
                })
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

    async fn stop_listening_locked(&self) {
        {
            let cancel = self.listener_cancel.lock().await;
            cancel.store(true, Ordering::Release);
        }
        {
            let mut handle = self.listen_handle.lock().await;
            if let Some(h) = handle.take() {
                h.abort();
            }
        }
        let tasks: Vec<JoinHandle<()>> = {
            let mut guard = self.forward_tasks.lock().await;
            guard.drain(..).collect()
        };
        for task in &tasks {
            task.abort();
        }
        for task in tasks {
            let _ = task.await;
        }
    }

    async fn stop_listening(&self) {
        let _lock = self.listen_lock.lock().await;
        self.stop_listening_locked().await;
    }

    /// Resolve a batch of user MIDs (`u...`) into [`ResolvedContact`] metadata using
    /// strictly `<= 100`-MID chunks against `TalkService` (`getContactsV2` -> `getContacts` ->
    /// `getContact` fallback) and cache all resolved names in `self.contact_names`.
    async fn resolve_contacts_batch(
        &self,
        client: &Client,
        mids: &[String],
    ) -> HashMap<String, ResolvedContact> {
        const CHUNK_SIZE: usize = 100;
        const MAX_SINGLE_LOOKUPS: usize = 15;

        let chunks = chunk_contact_mids(mids, CHUNK_SIZE);
        if chunks.is_empty() {
            return HashMap::new();
        }

        let mut resolved: HashMap<String, ResolvedContact> = HashMap::new();
        let mut single_lookups = 0usize;

        for chunk in chunks {
            // 1. Try getContactsV2 (returns GetContactsV2Response { contacts: map<mid, ContactEntry> })
            match client.base.talk().get_contacts_v2(&chunk).await {
                Ok(res) => {
                    for (mid, entry) in res["contacts"].entries() {
                        if mid.is_empty() {
                            continue;
                        }
                        let (name_opt, pic_opt) = extract_contact_info(entry);
                        if let Some(name) = name_opt {
                            let (is_muted, is_favorite) = extract_contact_flags(entry);
                            let avatar_url = pic_opt.and_then(|p| avatar_cdn_url(&p).ok());
                            resolved.insert(
                                mid,
                                ResolvedContact {
                                    name,
                                    avatar_url,
                                    is_muted,
                                    is_favorite,
                                },
                            );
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
                                let (is_muted, is_favorite) = extract_contact_flags(item);
                                let avatar_url = pic_opt.and_then(|p| avatar_cdn_url(&p).ok());
                                resolved.insert(
                                    mid,
                                    ResolvedContact {
                                        name,
                                        avatar_url,
                                        is_muted,
                                        is_favorite,
                                    },
                                );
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
            for mid in &chunk {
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
                            let (is_muted, is_favorite) = extract_contact_flags(&val);
                            let avatar_url = pic_opt.and_then(|p| avatar_cdn_url(&p).ok());
                            resolved.insert(
                                mid.clone(),
                                ResolvedContact {
                                    name,
                                    avatar_url,
                                    is_muted,
                                    is_favorite,
                                },
                            );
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
            for (mid, contact) in &resolved {
                names.insert(mid.clone(), contact.name.clone());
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

        if let Err(err) = self.session_storage.ensure_initialized_sync() {
            warn!("Unable to open session file for restoration: {err}");
            return Ok(None);
        }

        let saved_token = match self.session_storage.get_string(AUTH_TOKEN_KEY).await {
            Ok(Some(t)) if !t.trim().is_empty() => t,
            Ok(_) => match self.session_storage.get_string("authToken").await {
                Ok(Some(t)) if !t.trim().is_empty() => t,
                _ => return Ok(None),
            },
            Err(err) => {
                warn!("Failed to read stored auth token: {err}");
                return Ok(None);
            }
        };

        let refresh_token = self
            .session_storage
            .get_string("refreshToken")
            .await
            .ok()
            .flatten();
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
                let profile = Self::resolve_profile(&client).await?;
                {
                    let mut cached_mid = self.my_mid.write().await;
                    *cached_mid = Some(profile.my_mid.clone());
                }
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

        let profile = Self::resolve_profile(&client).await?;
        {
            let mut cached_mid = self.my_mid.write().await;
            *cached_mid = Some(profile.my_mid.clone());
        }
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
        Ok(self.fetch_chats_with_status().await?.chats)
    }

    async fn fetch_chats_with_status(&self) -> Result<ChatSyncReport> {
        let client = self.active_client().await?;
        let mut by_mid: HashMap<String, ChatSummary> = HashMap::new();
        let mut friends_ok = false;
        let mut groups_ok = false;
        let mut boxes_ok = false;

        // 1. Fetch contacts / friends using strictly chunked <=100-MID contact RPCs
        // (avoids LINE's INVALID_LENGTH LIMIT=100 rejection on accounts with >100 friends).
        let mut friend_mids: Vec<String> = match client
            .base
            .relation()
            .call("getUserFriendIds", tv!({"request": {"blockStatus": "ALL"}}))
            .await
        {
            Ok(res) => {
                friends_ok = true;
                res["userFriendMids"]
                    .as_list()
                    .unwrap_or_default()
                    .iter()
                    .filter_map(non_empty_trimmed)
                    .collect()
            }
            Err(err) => {
                debug!("getUserFriendIds failed; falling back to get_all_contact_ids: {err}");
                Vec::new()
            }
        };

        if friend_mids.is_empty() && !friends_ok {
            match client
                .base
                .talk()
                .get_all_contact_ids(tv!({"syncReason": "INTERNAL"}))
                .await
            {
                Ok(res) => {
                    friends_ok = true;
                    friend_mids = res
                        .as_list()
                        .unwrap_or_default()
                        .iter()
                        .filter_map(non_empty_trimmed)
                        .collect();
                }
                Err(err) => {
                    warn!("get_all_contact_ids fallback failed during chat list refresh: {err}");
                }
            }
        }

        if !friend_mids.is_empty() {
            let resolved = self.resolve_contacts_batch(&client, &friend_mids).await;
            for (mid, contact) in resolved {
                by_mid
                    .entry(mid.clone())
                    .and_modify(|existing| {
                        if existing.name.is_empty() || existing.name == existing.chat_mid {
                            existing.name = contact.name.clone();
                        }
                        if existing.avatar_url.is_none() && contact.avatar_url.is_some() {
                            existing.avatar_url = contact.avatar_url.clone();
                        }
                        existing.is_muted = contact.is_muted;
                        existing.is_favorite = contact.is_favorite;
                    })
                    .or_insert_with(|| ChatSummary {
                        chat_mid: mid,
                        name: contact.name,
                        chat_type: ChatType::User,
                        avatar_url: contact.avatar_url,
                        avatar_local_path: None,
                        last_message_preview: String::new(),
                        last_message_at: 0,
                        unread_count: 0,
                        is_e2ee_enabled: false,
                        is_muted: contact.is_muted,
                        is_favorite: contact.is_favorite,
                    });
            }
        }

        // 2. Fetch joined group chats
        match client.fetch_joined_chats().await {
            Ok(groups) => {
                groups_ok = true;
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
                    let avatar_url = non_empty_trimmed(&group.raw["picturePath"])
                        .and_then(|p| avatar_cdn_url(&p).ok());
                    let is_muted = group.raw["notificationDisabled"].as_bool().unwrap_or(false);
                    let is_favorite = group.raw["favoriteTimestamp"]
                        .as_i64()
                        .is_some_and(|ts| ts > 0);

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
                            existing.is_muted = is_muted;
                            existing.is_favorite = is_favorite;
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
                            is_muted,
                            is_favorite,
                        });
                }
            }
            Err(err) => {
                warn!("fetch_joined_chats failed during chat list refresh: {err}");
            }
        }

        // 3. Fetch message boxes (unread counts + latest message preview/timestamps) with pagination
        let mut min_chat_id: Option<String> = None;
        let mut seen_box_ids: HashSet<String> = HashSet::new();
        let names_snapshot = self.contact_names.read().await.clone();

        for _page_idx in 0..MAX_MESSAGE_BOX_PAGES {
            let query = MessageBoxQuery {
                min_chat_id: min_chat_id.clone(),
                active_only: true,
                limit: 100,
                with_unread_count: true,
                last_messages: 1,
                ..Default::default()
            };
            match client.base.talk().message_box_page(&query).await {
                Ok(page) => {
                    boxes_ok = true;
                    let boxes = page["messageBoxes"].as_list().unwrap_or_default();
                    if boxes.is_empty() {
                        break;
                    }
                    let mut last_cursor_id: Option<String> = None;
                    let mut newly_seen = 0usize;

                    for msg_box in boxes {
                        let chat_mid = match msg_box["id"].as_str() {
                            Some(id) if !id.is_empty() => id.to_string(),
                            _ => continue,
                        };
                        last_cursor_id = Some(chat_mid.clone());
                        if !seen_box_ids.insert(chat_mid.clone()) {
                            continue;
                        }
                        newly_seen += 1;

                        let chat_type = parse_chat_type(&msg_box["midType"], &chat_mid);
                        let unread_count = msg_box["unreadCount"]
                            .as_i64()
                            .map(|v| u32::try_from(v.max(0)).unwrap_or(u32::MAX))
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
                            let talk_msg =
                                match TalkMessage::from_raw(client.clone(), last_raw.clone()).await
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
                                    is_muted: false,
                                    is_favorite: false,
                                }
                            });
                    }

                    let has_next = page["hasNext"].as_bool();
                    if has_next == Some(false)
                        || boxes.len() < 100
                        || newly_seen == 0
                        || last_cursor_id.is_none()
                        || last_cursor_id == min_chat_id
                    {
                        break;
                    }
                    min_chat_id = last_cursor_id;
                }
                Err(err) => {
                    warn!("message_box_page failed during chat list refresh: {err}");
                    break;
                }
            }
        }

        if !friends_ok && !groups_ok && !boxes_ok {
            return Err(anyhow!("ไม่สามารถดึงรายการแชทจากเซิร์ฟเวอร์ LINE ได้"));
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
            for (mid, contact) in resolved {
                if let Some(chat) = by_mid.get_mut(&mid) {
                    chat.name = contact.name;
                    if chat.avatar_url.is_none() && contact.avatar_url.is_some() {
                        chat.avatar_url = contact.avatar_url;
                    }
                    chat.is_muted = contact.is_muted;
                    chat.is_favorite = contact.is_favorite;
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
                                .and_then(|p| avatar_cdn_url(&p).ok());
                            let has_muted_field = !item["notificationDisabled"].is_null();
                            let has_fav_field = !item["favoriteTimestamp"].is_null();
                            let is_muted = item["notificationDisabled"].as_bool().unwrap_or(false);
                            let is_favorite = item["favoriteTimestamp"]
                                .as_i64()
                                .is_some_and(|ts| ts > 0);
                            if let Some(chat) = by_mid.get_mut(&mid) {
                                if let Some(name) = name_opt {
                                    chat.name = name;
                                }
                                if chat.avatar_url.is_none() && avatar_url.is_some() {
                                    chat.avatar_url = avatar_url;
                                }
                                if has_muted_field {
                                    chat.is_muted = is_muted;
                                }
                                if has_fav_field {
                                    chat.is_favorite = is_favorite;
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
        Ok(ChatSyncReport {
            chats,
            friends_ok,
            groups_ok,
            boxes_ok,
        })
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

    async fn send_text(
        &self,
        chat_mid: &str,
        text: &str,
        reply_to_message_id: Option<&str>,
    ) -> Result<ChatMessage> {
        self.send_text_with_mentions(chat_mid, text, reply_to_message_id, &[])
            .await
    }

    async fn send_text_with_mentions(
        &self,
        chat_mid: &str,
        text: &str,
        reply_to_message_id: Option<&str>,
        mentions: &[TextMentionSpan],
    ) -> Result<ChatMessage> {
        let client = self.active_client().await?;
        let reply_id = reply_to_message_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let mut input = if mentions.is_empty() {
            MessageInput::text(text)
        } else {
            let decorations = build_mention_decorations(text, mentions);
            MessageInput::decorated(&decorations)
        };
        input.related_message_id = reply_id.clone();
        let sent = client
            .send_message(chat_mid, input)
            .await
            .with_context(|| format!("send_text failed for {chat_mid}"))?;
        let mut mapped = self.map_talk_message(&sent, Some(chat_mid)).await;
        if mapped.id.trim().is_empty() {
            mapped.id = next_synthetic_id("txt");
        }
        if mapped.sender_mid.trim().is_empty() {
            mapped.sender_mid = self.resolve_sender_mid(&client).await;
        }
        mapped.chat_mid = chat_mid.to_string();
        mapped.is_outgoing = true;
        mapped.content = MessageContent::Text(text.to_string());
        if mapped.reply_to_message_id.is_none() {
            mapped.reply_to_message_id = reply_id;
        }
        if mapped.created_at <= 0 {
            mapped.created_at = now_ms();
        }
        Ok(mapped)
    }

    async fn send_image(&self, chat_mid: &str, file_path: &Path) -> Result<ChatMessage> {
        let client = self.active_client().await?;
        let meta = tokio::fs::metadata(file_path)
            .await
            .with_context(|| format!("ไม่สามารถอ่านข้อมูลไฟล์รูปภาพ {}", file_path.display()))?;
        anyhow::ensure!(meta.is_file(), "เส้นทางรูปภาพไม่ใช่ไฟล์ปกติ");
        anyhow::ensure!(meta.len() > 0, "ไฟล์รูปภาพว่างเปล่า");
        anyhow::ensure!(
            meta.len() <= MAX_IMAGE_UPLOAD_BYTES,
            "ไฟล์รูปภาพมีขนาดใหญ่เกินกำหนด (สูงสุด 50 MB)"
        );

        let bytes = tokio::fs::read(file_path)
            .await
            .with_context(|| format!("failed to read image file {}", file_path.display()))?;

        let mut obs_file = ObsFile::new(bytes);
        if let Some(name) = file_path.file_name().and_then(|n| n.to_str()) {
            obs_file = obs_file.name(name);
        }

        let mut opts = MediaOptions::new();
        let path_for_dims = file_path.to_path_buf();
        if let Ok(Ok((w, h))) =
            tokio::task::spawn_blocking(move || image::image_dimensions(&path_for_dims)).await
        {
            opts = opts.size(w, h);
        }

        let sent = client
            .base
            .obs()
            .send_media(chat_mid, ObjType::Image, obs_file, opts)
            .await
            .with_context(|| format!("send_image failed for {chat_mid}"))?;

        let my_mid = self.resolve_sender_mid(&client).await;
        match sent {
            SentMedia::E2ee(raw) => {
                let talk_msg = match TalkMessage::from_raw(client.clone(), raw.clone()).await {
                    Ok(m) => m,
                    Err(_) => TalkMessage::new(client.clone(), raw.clone()),
                };
                let mut mapped = self.map_talk_message(&talk_msg, Some(chat_mid)).await;
                let msg_id = if mapped.id.is_empty() {
                    next_synthetic_id("img")
                } else {
                    mapped.id.clone()
                };
                {
                    let mut raw_cache = self.raw_messages.write().await;
                    cache_raw_message_locked(&mut raw_cache, msg_id.clone(), raw);
                }
                mapped.id = msg_id.clone();
                mapped.chat_mid = chat_mid.to_string();
                if mapped.sender_mid.trim().is_empty() {
                    mapped.sender_mid = my_mid;
                }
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
                    next_synthetic_id("img")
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
                    reply_to_message_id: None,
                    is_unsent: false,
                    reactions: Vec::new(),
                })
            }
        }
    }

    async fn send_file(&self, chat_mid: &str, file_path: &Path) -> Result<ChatMessage> {
        let client = self.active_client().await?;
        let meta = tokio::fs::metadata(file_path)
            .await
            .with_context(|| format!("ไม่สามารถอ่านข้อมูลไฟล์ {}", file_path.display()))?;
        anyhow::ensure!(meta.is_file(), "เส้นทางไฟล์ไม่ใช่ไฟล์ปกติ");
        anyhow::ensure!(
            meta.len() <= MAX_FILE_UPLOAD_BYTES,
            "ไฟล์มีขนาดใหญ่เกินกำหนด (สูงสุด 256 MB)"
        );

        let bytes = tokio::fs::read(file_path)
            .await
            .with_context(|| format!("failed to read file {}", file_path.display()))?;

        let file_name = file_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "file".to_string());
        let file_size = bytes.len() as u64;

        let obs_file = ObsFile::new(bytes).name(&file_name);
        let sent = client
            .base
            .obs()
            .send_media(chat_mid, ObjType::File, obs_file, MediaOptions::default())
            .await
            .with_context(|| format!("send_file failed for {chat_mid}"))?;

        let my_mid = self.resolve_sender_mid(&client).await;
        match sent {
            SentMedia::E2ee(raw) => {
                let talk_msg = match TalkMessage::from_raw(client.clone(), raw.clone()).await {
                    Ok(m) => m,
                    Err(_) => TalkMessage::new(client.clone(), raw.clone()),
                };
                let mut mapped = self.map_talk_message(&talk_msg, Some(chat_mid)).await;
                let msg_id = if mapped.id.is_empty() {
                    next_synthetic_id("file")
                } else {
                    mapped.id.clone()
                };
                {
                    let mut raw_cache = self.raw_messages.write().await;
                    cache_raw_message_locked(&mut raw_cache, msg_id.clone(), raw);
                }
                mapped.id = msg_id.clone();
                mapped.chat_mid = chat_mid.to_string();
                if mapped.sender_mid.trim().is_empty() {
                    mapped.sender_mid = my_mid;
                }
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
                    next_synthetic_id("file")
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
                    reply_to_message_id: None,
                    is_unsent: false,
                    reactions: Vec::new(),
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
            mapped.id = format!("{}-{sticker_id}", next_synthetic_id("local-stk"));
        }
        if mapped.sender_mid.trim().is_empty() {
            mapped.sender_mid = self.resolve_sender_mid(&client).await;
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
                if !is_valid_package_id(&pkg_id) {
                    continue;
                }
                let http = self.http.clone();
                let sem = Arc::clone(&sem);
                join_set.spawn(async move {
                    let Ok(_permit) = sem.acquire_owned().await else {
                        return (idx, None);
                    };
                    let url = format!(
                        "https://stickershop.line-scdn.net/stickershop/v1/product/{pkg_id}/android/productInfo.meta"
                    );
                    let mut resp = match http.get(&url).send().await {
                        Ok(r) => r,
                        Err(first_err) => {
                            tokio::time::sleep(Duration::from_millis(300)).await;
                            match http.get(&url).send().await {
                                Ok(r) => r,
                                Err(err) => {
                                    debug!(
                                        "Failed to fetch productInfo.meta for pack {pkg_id} after retry (first={first_err}): {err}"
                                    );
                                    return (idx, None);
                                }
                            }
                        }
                    };
                    if !resp.status().is_success() {
                        debug!(
                            "productInfo.meta HTTP {} for sticker pack {pkg_id}",
                            resp.status()
                        );
                        return (idx, None);
                    }
                    if resp
                        .content_length()
                        .is_some_and(|len| len > MAX_STICKER_META_BYTES as u64)
                    {
                        debug!("productInfo.meta exceeded size cap for pack {pkg_id}");
                        return (idx, None);
                    }
                    let mut body_bytes = Vec::new();
                    while let Ok(Some(chunk)) = resp.chunk().await {
                        if body_bytes.len().saturating_add(chunk.len()) > MAX_STICKER_META_BYTES {
                            debug!("productInfo.meta stream exceeded size cap for pack {pkg_id}");
                            return (idx, None);
                        }
                        body_bytes.extend_from_slice(&chunk);
                    }
                    let Ok(body) = String::from_utf8(body_bytes) else {
                        debug!("productInfo.meta invalid UTF-8 for pack {pkg_id}");
                        return (idx, None);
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
            let is_e2ee = raw["chunks"].as_list().is_some_and(|c| !c.is_empty())
                || raw["contentMetadata"].get("e2eeVersion").is_some();
            let talk_msg = TalkMessage::new(client.clone(), raw);
            match talk_msg.data(preview).await {
                Ok(bytes) if !bytes.is_empty() => {
                    return Ok(bytes);
                }
                Ok(_) if is_e2ee => {
                    return Err(anyhow!(
                        "ไม่สามารถถอดรหัสไฟล์สื่อ E2EE ได้ (ได้ข้อมูลว่างสำหรับ {message_id})"
                    ));
                }
                Err(err) if is_e2ee => {
                    return Err(err).with_context(|| {
                        format!("ไม่สามารถดาวน์โหลดหรือถอดรหัสไฟล์สื่อ E2EE สำหรับ {message_id}")
                    });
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

    async fn export_raw_media_meta(&self, message_id: &str) -> Option<String> {
        let raw = {
            let cache = self.raw_messages.read().await;
            cache.get(message_id).cloned()?
        };
        let encoded = encode_thrift_value(&raw);
        serde_json::to_string(&encoded).ok()
    }

    async fn import_raw_media_meta(&self, message_id: &str, raw_json: &str) -> Result<()> {
        if message_id.trim().is_empty() || raw_json.trim().is_empty() {
            return Ok(());
        }
        {
            let cache = self.raw_messages.read().await;
            if cache.contains_key(message_id) {
                return Ok(());
            }
        }
        let parsed: serde_json::Value = serde_json::from_str(raw_json)
            .with_context(|| format!("failed to parse persisted raw media JSON for {message_id}"))?;
        let value = decode_thrift_value(&parsed)
            .with_context(|| format!("failed to decode persisted Thrift value for {message_id}"))?;
        let mut cache = self.raw_messages.write().await;
        if !cache.contains_key(message_id) {
            cache_raw_message_locked(&mut cache, message_id.to_string(), value);
        }
        Ok(())
    }

    async fn evict_raw_media_meta(&self, message_id: &str) {
        let mut cache = self.raw_messages.write().await;
        cache.remove(message_id);
    }

    async fn mark_chat_read(&self, chat_mid: &str, last_message_id: &str) -> Result<()> {
        if chat_mid.trim().is_empty() || last_message_id.trim().is_empty() {
            return Ok(());
        }
        let client = self.active_client().await?;
        let seq = client
            .base
            .get_reqseq("talk")
            .await
            .context("failed to get talk reqseq for sendChatChecked")?;
        client
            .base
            .talk()
            .call(
                "sendChatChecked",
                tv!({
                    "seq": seq,
                    "chatMid": chat_mid,
                    "lastMessageId": last_message_id,
                    "sessionId": 0
                }),
            )
            .await
            .with_context(|| format!("sendChatChecked failed for {chat_mid}"))?;
        Ok(())
    }

    async fn fetch_read_range(&self, chat_mid: &str) -> Result<Vec<ReadReceipt>> {
        if chat_mid.trim().is_empty() {
            return Ok(Vec::new());
        }
        let client = self.active_client().await?;
        let raw = client
            .base
            .talk()
            .call(
                "getMessageReadRange",
                tv!({
                    "chatIds": [chat_mid],
                    "syncReason": "INTERNAL"
                }),
            )
            .await
            .with_context(|| format!("getMessageReadRange failed for {chat_mid}"))?;
        Ok(parse_read_range_response(chat_mid, &raw))
    }

    async fn react_message(
        &self,
        _chat_mid: &str,
        message_id: &str,
        reaction: Option<ReactionKind>,
    ) -> Result<()> {
        let client = self.active_client().await?;
        let req_seq = client
            .base
            .get_reqseq("talk")
            .await
            .context("failed to get talk reqseq for reaction")?;
        match reaction {
            Some(kind) => {
                client
                    .base
                    .talk()
                    .call(
                        "react",
                        tv!({
                            "reactRequest": {
                                "reqSeq": req_seq,
                                "messageId": message_id,
                                "reactionType": {
                                    "predefinedReactionType": kind.as_str()
                                }
                            }
                        }),
                    )
                    .await
                    .with_context(|| format!("react failed for message {message_id}"))?;
            }
            None => {
                let numeric_id: i64 = message_id.trim().parse().map_err(|_| {
                    anyhow!(
                        "cancelReaction requires a numeric LINE message id, got '{message_id}'"
                    )
                })?;
                client
                    .base
                    .talk()
                    .call(
                        "cancelReaction",
                        tv!({
                            "cancelReactionRequest": {
                                "reqSeq": req_seq,
                                "messageId": numeric_id
                            }
                        }),
                    )
                    .await
                    .with_context(|| format!("cancelReaction failed for message {message_id}"))?;
            }
        }
        Ok(())
    }

    async fn unsend_message(&self, _chat_mid: &str, message_id: &str) -> Result<()> {
        let client = self.active_client().await?;
        let seq = client
            .base
            .get_reqseq("talk")
            .await
            .context("failed to get talk reqseq for unsendMessage")?;
        client
            .base
            .talk()
            .call(
                "unsendMessage",
                tv!({
                    "seq": seq,
                    "messageId": message_id
                }),
            )
            .await
            .with_context(|| format!("unsendMessage failed for message {message_id}"))?;
        Ok(())
    }

    async fn set_chat_muted(
        &self,
        chat_mid: &str,
        chat_type: ChatType,
        muted: bool,
    ) -> Result<()> {
        let client = self.active_client().await?;
        match chat_type {
            ChatType::User => {
                client
                    .base
                    .talk()
                    .update_notification_setting(chat_mid, muted)
                    .await
                    .with_context(|| format!("update_notification_setting failed for {chat_mid}"))?;
            }
            ChatType::Group | ChatType::Room => {
                let seq = client
                    .base
                    .get_reqseq("talk")
                    .await
                    .context("failed to get talk reqseq for updateChat mute")?;
                client
                    .base
                    .talk()
                    .call(
                        "updateChat",
                        tv!({
                            "request": {
                                "reqSeq": seq,
                                "updatedAttribute": "NOTIFICATION_SETTING",
                                "chat": {
                                    "chatMid": chat_mid,
                                    "notificationDisabled": muted
                                }
                            }
                        }),
                    )
                    .await
                    .with_context(|| format!("updateChat(NOTIFICATION_SETTING) failed for {chat_mid}"))?;
            }
        }
        Ok(())
    }

    async fn set_chat_favorite(
        &self,
        chat_mid: &str,
        chat_type: ChatType,
        favorite: bool,
    ) -> Result<()> {
        let client = self.active_client().await?;
        let seq = client
            .base
            .get_reqseq("talk")
            .await
            .context("failed to get talk reqseq for favorite update")?;
        match chat_type {
            ChatType::User => {
                let val = if favorite { "true" } else { "false" };
                client
                    .base
                    .talk()
                    .call(
                        "updateContactSetting",
                        tv!({
                            "reqSeq": seq,
                            "mid": chat_mid,
                            "flag": "CONTACT_SETTING_FAVORITE",
                            "value": val
                        }),
                    )
                    .await
                    .with_context(|| {
                        format!("updateContactSetting(FAVORITE) failed for {chat_mid}")
                    })?;
            }
            ChatType::Group | ChatType::Room => {
                let ts = if favorite { now_ms() } else { 0 };
                client
                    .base
                    .talk()
                    .call(
                        "updateChat",
                        tv!({
                            "request": {
                                "reqSeq": seq,
                                "updatedAttribute": "FAVORITE_TIMESTAMP",
                                "chat": {
                                    "chatMid": chat_mid,
                                    "favoriteTimestamp": ts
                                }
                            }
                        }),
                    )
                    .await
                    .with_context(|| {
                        format!("updateChat(FAVORITE_TIMESTAMP) failed for {chat_mid}")
                    })?;
            }
        }
        Ok(())
    }

    async fn fetch_announcements(&self, chat_mid: &str) -> Result<Vec<ChatAnnouncement>> {
        if chat_mid.trim().is_empty() {
            return Ok(Vec::new());
        }
        let client = self.active_client().await?;
        let raw = client
            .base
            .talk()
            .call("getChatRoomAnnouncements", tv!({"chatRoomMid": chat_mid}))
            .await
            .with_context(|| format!("getChatRoomAnnouncements failed for {chat_mid}"))?;
        Ok(parse_announcements_response(chat_mid, &raw))
    }

    async fn announce_message(&self, chat_mid: &str, message_id: &str, text: &str) -> Result<()> {
        let client = self.active_client().await?;
        let seq = client
            .base
            .get_reqseq("talk")
            .await
            .context("failed to get talk reqseq for createChatRoomAnnouncement")?;
        let link = format!("line://nv/chatMsg?chatId={chat_mid}&messageId={message_id}");
        client
            .base
            .talk()
            .call(
                "createChatRoomAnnouncement",
                tv!({
                    "reqSeq": seq,
                    "chatRoomMid": chat_mid,
                    "type": "MESSAGE",
                    "contents": {
                        "displayFields": 5,
                        "text": text,
                        "link": link
                    }
                }),
            )
            .await
            .with_context(|| format!("createChatRoomAnnouncement failed for {chat_mid}"))?;
        Ok(())
    }

    async fn remove_announcement(&self, chat_mid: &str, announcement_seq: i64) -> Result<()> {
        let client = self.active_client().await?;
        let seq = client
            .base
            .get_reqseq("talk")
            .await
            .context("failed to get talk reqseq for removeChatRoomAnnouncement")?;
        client
            .base
            .talk()
            .call(
                "removeChatRoomAnnouncement",
                tv!({
                    "reqSeq": seq,
                    "chatRoomMid": chat_mid,
                    "announcementSeq": announcement_seq
                }),
            )
            .await
            .with_context(|| format!("removeChatRoomAnnouncement failed for {chat_mid}"))?;
        Ok(())
    }

    async fn start_listening(&self, event_tx: mpsc::UnboundedSender<ProtocolEvent>) -> Result<()> {
        let _lock = self.listen_lock.lock().await;
        let client = self.active_client().await?;
        self.stop_listening_locked().await;

        let cancel = Arc::new(AtomicBool::new(false));
        {
            let mut guard = self.listener_cancel.lock().await;
            *guard = Arc::clone(&cancel);
        }

        let mut talk_rx = client.subscribe();
        let mut base_rx = client.base.subscribe();
        let handle = client.listen(ListenOptions {
            talk: true,
            square: false,
            polling: false,
        });

        {
            let mut guard = self.listen_handle.lock().await;
            if let Some(old) = guard.take() {
                old.abort();
            }
            *guard = Some(handle);
        }

        let _ = event_tx.send(ProtocolEvent::ConnectionState(ConnectionState::Connected));

        let raw_messages = Arc::clone(&self.raw_messages);
        let contact_names = Arc::clone(&self.contact_names);
        let client_slot = Arc::clone(&self.client);
        let listen_handle_slot = Arc::clone(&self.listen_handle);
        let session_storage = self.session_storage.clone();
        let msg_cancel = Arc::clone(&cancel);
        let mut client_for_msgs = client.clone();

        let listener_task = tokio::spawn(async move {
            let mut reconnect_attempt: u32 = 0;
            let mut base_open = true;
            loop {
                if msg_cancel.load(Ordering::Acquire) {
                    break;
                }
                tokio::select! {
                    talk_res = talk_rx.recv() => {
                        match talk_res {
                            Ok(HighLevelEvent::Message(talk_msg)) => {
                                if msg_cancel.load(Ordering::Acquire) {
                                    break;
                                }
                                reconnect_attempt = 0;
                                let mut mapped = map_talk_message_with_caches(
                                    &talk_msg,
                                    None,
                                    &raw_messages,
                                    &contact_names,
                                )
                                .await;
                                if msg_cancel.load(Ordering::Acquire) {
                                    break;
                                }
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
                                            if msg_cancel.load(Ordering::Acquire) {
                                                break;
                                            }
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
                                if msg_cancel.load(Ordering::Acquire)
                                    || event_tx.send(ProtocolEvent::Message(mapped)).is_err()
                                {
                                    break;
                                }
                            }
                            Ok(HighLevelEvent::Talk(talk_ev)) => {
                                if msg_cancel.load(Ordering::Acquire) {
                                    break;
                                }
                                reconnect_attempt = 0;
                                let proto_ev = match talk_ev {
                                    TalkEvent::Read {
                                        chat_mid,
                                        reader_mid,
                                        message_id,
                                    } => Some(ProtocolEvent::ReadReceipt(ReadReceipt {
                                        chat_mid,
                                        reader_mid,
                                        last_read_message_id: message_id,
                                        read_at: now_ms(),
                                    })),
                                    TalkEvent::ChatChecked {
                                        chat_mid,
                                        message_id,
                                    } => Some(ProtocolEvent::ChatChecked {
                                        chat_mid,
                                        message_id,
                                    }),
                                    TalkEvent::Unsend {
                                        chat_mid,
                                        message_id,
                                    } => Some(ProtocolEvent::MessageUnsent {
                                        chat_mid,
                                        message_id,
                                    }),
                                    TalkEvent::Reaction(ev) => Some(ProtocolEvent::MessageReaction {
                                        chat_mid: ev.chat_mid,
                                        message_id: ev.message_id,
                                        reactor_mid: ev.reactor_mid,
                                        reaction: map_line_reaction(ev.reaction),
                                    }),
                                    _ => None,
                                };
                                if let Some(ev) = proto_ev {
                                    if event_tx.send(ev).is_err() {
                                        break;
                                    }
                                }
                            }
                            Ok(_) => {}
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                                warn!("LINE event listener lagged by {skipped} events; triggering catch-up sync");
                                let _ = event_tx.send(ProtocolEvent::SyncRequired);
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                                if msg_cancel.load(Ordering::Acquire) {
                                    break;
                                }
                                if client_slot.read().await.is_none() {
                                    let _ = event_tx.send(ProtocolEvent::ConnectionState(
                                        ConnectionState::Disconnected("ไม่ได้เข้าสู่ระบบ".to_string()),
                                    ));
                                    break;
                                }
                                reconnect_attempt = reconnect_attempt.saturating_add(1);
                                if event_tx
                                    .send(ProtocolEvent::ConnectionState(
                                        ConnectionState::Reconnecting {
                                            attempt: reconnect_attempt,
                                        },
                                    ))
                                    .is_err()
                                {
                                    break;
                                }
                                let wait_secs = reconnect_backoff_secs(reconnect_attempt);
                                warn!(
                                    "LINE event stream closed; reconnecting (attempt #{reconnect_attempt}) in {wait_secs}s"
                                );
                                tokio::time::sleep(Duration::from_secs(wait_secs)).await;

                                if msg_cancel.load(Ordering::Acquire) {
                                    break;
                                }
                                let Some(active_client) = client_slot.read().await.clone() else {
                                    let _ = event_tx.send(ProtocolEvent::ConnectionState(
                                        ConnectionState::Disconnected("ไม่ได้เข้าสู่ระบบ".to_string()),
                                    ));
                                    break;
                                };
                                talk_rx = active_client.subscribe();
                                base_rx = active_client.base.subscribe();
                                base_open = true;
                                let new_handle = active_client.listen(ListenOptions {
                                    talk: true,
                                    square: false,
                                    polling: false,
                                });
                                {
                                    let mut guard = listen_handle_slot.lock().await;
                                    if msg_cancel.load(Ordering::Acquire) {
                                        new_handle.abort();
                                        break;
                                    }
                                    if let Some(old) = guard.take() {
                                        old.abort();
                                    }
                                    *guard = Some(new_handle);
                                }
                                client_for_msgs = active_client;
                                if event_tx
                                    .send(ProtocolEvent::ConnectionState(ConnectionState::Connected))
                                    .is_err()
                                {
                                    break;
                                }
                                let _ = event_tx.send(ProtocolEvent::SyncRequired);
                            }
                        }
                    }
                    base_res = base_rx.recv(), if base_open => {
                        match base_res {
                            Ok(BaseEvent::UpdateAuthToken(new_token)) => {
                                if !msg_cancel.load(Ordering::Acquire) {
                                    if let Err(err) = session_storage
                                        .set(AUTH_TOKEN_KEY, StorageValue::String(new_token))
                                        .await
                                    {
                                        warn!("Failed to persist updated LINE auth token: {err}");
                                    }
                                }
                            }
                            Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                                base_open = false;
                            }
                        }
                    }
                }
            }
        });

        {
            let mut tasks = self.forward_tasks.lock().await;
            tasks.push(listener_task);
        }

        Ok(())
    }

    async fn logout(&self) -> Result<()> {
        self.stop_listening().await;
        let active_client = {
            let mut guard = self.client.write().await;
            guard.take()
        };
        {
            let mut cached_mid = self.my_mid.write().await;
            *cached_mid = None;
        }
        if let Some(client) = active_client {
            match tokio::time::timeout(Duration::from_secs(5), client.base.auth().logout()).await {
                Ok(Ok(())) => {}
                Ok(Err(err)) => {
                    warn!("Server-side LINE logout failed (continuing local logout): {err}");
                }
                Err(_) => {
                    warn!("Server-side LINE logout timed out after 5s (continuing local logout)");
                }
            }
        }
        {
            let mut raw = self.raw_messages.write().await;
            raw.clear();
        }
        {
            let mut names = self.contact_names.write().await;
            names.clear();
        }
        self.session_storage.remove_file().await?;
        Ok(())
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn utf16_offset_to_byte_index(text: &str, target_utf16: usize) -> Option<usize> {
    let mut utf16 = 0usize;
    for (byte_idx, ch) in text.char_indices() {
        if utf16 == target_utf16 {
            return Some(byte_idx);
        }
        utf16 += ch.len_utf16();
        if utf16 > target_utf16 {
            return None;
        }
    }
    (utf16 == target_utf16).then_some(text.len())
}

fn build_mention_decorations(text: &str, mentions: &[TextMentionSpan]) -> Vec<Decoration> {
    let mut spans: Vec<&TextMentionSpan> = mentions
        .iter()
        .filter(|m| m.end_utf16 > m.start_utf16)
        .collect();
    spans.sort_by_key(|m| m.start_utf16);

    let mut decorations = Vec::new();
    let mut byte_cursor = 0usize;
    for span in spans {
        let Some(start_byte) = utf16_offset_to_byte_index(text, span.start_utf16) else {
            continue;
        };
        let Some(end_byte) = utf16_offset_to_byte_index(text, span.end_utf16) else {
            continue;
        };
        if start_byte < byte_cursor || end_byte <= start_byte {
            continue;
        }
        if start_byte > byte_cursor {
            decorations.push(Decoration::text(text[byte_cursor..start_byte].to_string()));
        }
        let mention_text = text[start_byte..end_byte].to_string();
        match span.mid.as_deref().map(str::trim).filter(|m| !m.is_empty()) {
            Some(mid) => decorations.push(Decoration::mention(mid, mention_text)),
            None => decorations.push(Decoration::mention_all(mention_text)),
        }
        byte_cursor = end_byte;
    }
    if byte_cursor < text.len() {
        decorations.push(Decoration::text(text[byte_cursor..].to_string()));
    }
    decorations
}

#[cfg(test)]
mod tests {
    use super::*;
    use mapper::{format_chat_event_summary, resolve_chat_event_arg};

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

    #[tokio::test]
    async fn private_file_storage_concurrent_writes_preserve_all_keys_and_0600() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let session_path = tmp.path().join("data").join("session.json");
        let shared = PrivateFileStorage::new(&session_path)?;

        let mut join_set = JoinSet::new();
        for i in 0..24 {
            let handle = shared.clone();
            join_set.spawn(async move {
                handle
                    .set(&format!("key_{i}"), StorageValue::String(format!("val_{i}")))
                    .await
            });
        }
        while let Some(res) = join_set.join_next().await {
            res??;
        }

        let all = shared.get_all().await?;
        assert_eq!(all.len(), 24, "every concurrent key write must survive");
        for i in 0..24 {
            assert_eq!(
                all.get(&format!("key_{i}")).and_then(|v| v.as_str()),
                Some(format!("val_{i}").as_str())
            );
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let file_mode = std::fs::metadata(&session_path)?.permissions().mode() & 0o777;
            assert_eq!(file_mode, 0o600);
            let dir_mode = std::fs::metadata(session_path.parent().unwrap())?
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(dir_mode, 0o700);
        }

        shared.remove_file().await?;
        assert!(!session_path.exists());
        Ok(())
    }

    #[test]
    fn validate_resolved_mid_rejects_empty_and_unknown_mid() {
        assert!(validate_resolved_mid(None, None).is_err());
        assert!(validate_resolved_mid(Some(""), Some("".into())).is_err());
        assert!(validate_resolved_mid(Some("   "), Some("unknown_mid".into())).is_err());
        assert!(validate_resolved_mid(Some("unknown_mid"), None).is_err());
        assert_eq!(
            validate_resolved_mid(Some("unknown_mid"), Some("u12345".into())).unwrap(),
            "u12345"
        );
        assert_eq!(
            validate_resolved_mid(Some(" u999 "), None).unwrap(),
            "u999"
        );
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

    #[test]
    fn parse_read_range_response_handles_named_numeric_list_and_single_objects() {
        // 1. Standard list<TMessageReadRange> with named fields and multiple entries per reader
        let named_list = tv!([
            {
                "chatId": "c_other",
                "ranges": {
                    "u_ignore": [{ "endMessageId": 99999, "endTime": 5000 }]
                }
            },
            {
                "chatId": "c_rust",
                "ranges": {
                    "u_alice": [
                        { "startMessageId": 100, "endMessageId": 150, "endTime": 1000 },
                        { "startMessageId": 151, "endMessageId": 250, "endTime": 2000 }
                    ],
                    "u_bob": [
                        { "startMessageId": 100, "endMessageId": 180, "endTime": 1500 }
                    ]
                }
            }
        ]);
        let receipts = parse_read_range_response("c_rust", &named_list);
        assert_eq!(
            receipts,
            vec![
                ReadReceipt {
                    chat_mid: "c_rust".to_string(),
                    reader_mid: "u_alice".to_string(),
                    last_read_message_id: "250".to_string(),
                    read_at: 2000,
                },
                ReadReceipt {
                    chat_mid: "c_rust".to_string(),
                    reader_mid: "u_bob".to_string(),
                    last_read_message_id: "180".to_string(),
                    read_at: 1500,
                },
            ]
        );

        // 2. Raw Thrift numeric field IDs (`1` = startMessageId, `2` = endMessageId, `4` = endTime)
        let numeric_list = tv!([
            {
                "chatId": "u_mint",
                "ranges": {
                    "u_mint": [
                        { "1": 1000, "2": 2000, "3": 100, "4": 200 },
                        { "1": 2001, "2": 3500, "3": 201, "4": 450 }
                    ]
                }
            }
        ]);
        assert_eq!(
            parse_read_range_response("u_mint", &numeric_list),
            vec![ReadReceipt {
                chat_mid: "u_mint".to_string(),
                reader_mid: "u_mint".to_string(),
                last_read_message_id: "3500".to_string(),
                read_at: 450,
            }]
        );

        // 3. Single TMessageReadRange object fallback with string message IDs
        let single_obj = tv!({
            "chatId": "u_alice",
            "ranges": {
                "u_alice": { "endMessageId": "5001", "endTime": 900 }
            }
        });
        assert_eq!(
            parse_read_range_response("u_alice", &single_obj),
            vec![ReadReceipt {
                chat_mid: "u_alice".to_string(),
                reader_mid: "u_alice".to_string(),
                last_read_message_id: "5001".to_string(),
                read_at: 900,
            }]
        );
    }

    #[test]
    fn map_line_reaction_maps_predefined_and_ignores_undo_or_all() {
        use crate::domain::ReactionKind;
        use line_rs::client::ReactionType;

        assert_eq!(map_line_reaction(Some(ReactionType::Nice)), Some(ReactionKind::Nice));
        assert_eq!(map_line_reaction(Some(ReactionType::Love)), Some(ReactionKind::Love));
        assert_eq!(map_line_reaction(Some(ReactionType::Fun)), Some(ReactionKind::Fun));
        assert_eq!(map_line_reaction(Some(ReactionType::Amazing)), Some(ReactionKind::Amazing));
        assert_eq!(map_line_reaction(Some(ReactionType::Sad)), Some(ReactionKind::Sad));
        assert_eq!(map_line_reaction(Some(ReactionType::Omg)), Some(ReactionKind::Omg));
        assert_eq!(map_line_reaction(Some(ReactionType::Undo)), None);
        assert_eq!(map_line_reaction(Some(ReactionType::All)), None);
        assert_eq!(map_line_reaction(None), None);
    }

    #[test]
    fn parse_announcements_response_extracts_message_id_and_sorts_newest_first() {
        let raw = tv!([
            {
                "announcementSeq": 10,
                "creatorMid": "u_alice",
                "createdTime": 1000,
                "contents": {
                    "text": "ประกาศเก่า",
                    "link": "line://nv/chatMsg?chatId=c_rust&messageId=1111"
                }
            },
            {
                "announcementSeq": 12,
                "creatorMid": "u_somchai",
                "createdTime": 2000,
                "contents": {
                    "text": "นัดเจอกันวันเสาร์ 10:00 น.",
                    "link": "line://nv/chatMsg?chatId=c_rust&messageId=2222&foo=bar"
                }
            }
        ]);

        let parsed = parse_announcements_response("c_rust", &raw);
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].seq, 12);
        assert_eq!(parsed[0].message_id.as_deref(), Some("2222"));
        assert_eq!(parsed[0].text, "นัดเจอกันวันเสาร์ 10:00 น.");
        assert_eq!(parsed[0].creator_mid.as_deref(), Some("u_somchai"));
        assert_eq!(parsed[1].seq, 10);
        assert_eq!(parsed[1].message_id.as_deref(), Some("1111"));
    }

    #[test]
    fn reconnect_backoff_secs_grows_exponentially_and_caps_at_30s() {
        assert_eq!(reconnect_backoff_secs(1), 2);
        assert_eq!(reconnect_backoff_secs(2), 4);
        assert_eq!(reconnect_backoff_secs(3), 8);
        assert_eq!(reconnect_backoff_secs(4), 16);
        assert_eq!(reconnect_backoff_secs(5), 30);
        assert_eq!(reconnect_backoff_secs(6), 30);
        assert_eq!(reconnect_backoff_secs(100), 30);
    }

    #[test]
    fn chunk_contact_mids_dedups_filters_non_users_and_caps_at_100() {
        let mut input: Vec<String> = (0..255).map(|i| format!("u{i:04}")).collect();
        // Inject duplicates, whitespace, empty strings, and group/room MIDs
        input.push(" u0001 ".to_string());
        input.push("u0100".to_string());
        input.push("c_group_1".to_string());
        input.push("r_room_1".to_string());
        input.push("   ".to_string());
        input.push("u".to_string());

        let chunks = chunk_contact_mids(&input, 100);
        assert_eq!(chunks.len(), 3);
        assert_eq!(chunks[0].len(), 100);
        assert_eq!(chunks[1].len(), 100);
        assert_eq!(chunks[2].len(), 55);
        assert!(chunks.iter().all(|c| c.len() <= 100));
        let total: usize = chunks.iter().map(Vec::len).sum();
        assert_eq!(total, 255);
        assert_eq!(chunks[0][0], "u0000");
        assert_eq!(chunks[2][54], "u0254");
    }

    #[test]
    fn extract_contact_flags_handles_v2_v3_nested_bool_and_timestamp_shapes() {
        let v2_entry = tv!({
            "contact": {
                "displayName": "Alice",
                "notificationDisabled": true,
                "favoriteTime": 1_700_000_000_000_i64
            }
        });
        assert_eq!(extract_contact_flags(&v2_entry), (true, true));

        let v3_entry = tv!({
            "notificationSettingEntry": {
                "notificationSetting": {
                    "mute": true
                }
            },
            "favoriteTimestamp": 0
        });
        assert_eq!(extract_contact_flags(&v3_entry), (true, false));

        let settings_and_bool = tv!({
            "settings": {
                "NOTIFICATION_DISABLE": "true"
            },
            "favorite": true
        });
        assert_eq!(extract_contact_flags(&settings_and_bool), (true, true));

        let defaults = tv!({
            "displayName": "Bob",
            "notificationDisabled": false,
            "favoriteTime": 0
        });
        assert_eq!(extract_contact_flags(&defaults), (false, false));
    }

    #[test]
    fn encode_and_decode_thrift_value_roundtrips_e2ee_message_losslessly() -> Result<()> {
        let mut raw = Value::object();
        raw.insert("id", Value::String("555123456".to_string()));
        raw.insert("from", Value::String("u_alice".to_string()));
        raw.insert("deliveredTime", Value::Int(1_735_000_000_123));
        raw.insert("ratio", Value::Double(1.5));
        raw.insert("hasContent", Value::Bool(true));
        raw.insert("empty", Value::Null);
        raw.insert(
            "chunks",
            Value::List(vec![
                Value::Binary(vec![0x00, 0x01, 0xfe, 0xff, 0xde, 0xad, 0xbe, 0xef]),
                Value::Binary(vec![0x10, 0x20, 0x30]),
            ]),
        );
        raw.insert(
            "contentMetadata",
            Value::Map(vec![
                (
                    Value::String("FILE_NAME".to_string()),
                    Value::String("รายงานลับ.pdf".to_string()),
                ),
                (Value::Int(7), Value::Binary(vec![0xaa, 0xbb])),
            ]),
        );

        let encoded = encode_thrift_value(&raw);
        let json = serde_json::to_string(&encoded)?;
        let parsed: serde_json::Value = serde_json::from_str(&json)?;
        let decoded = decode_thrift_value(&parsed)?;
        assert_eq!(decoded, raw);

        // Non-finite doubles round-trip losslessly.
        for special in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let enc = encode_thrift_value(&Value::Double(special));
            let s = serde_json::to_string(&enc)?;
            let dec = decode_thrift_value(&serde_json::from_str(&s)?)?;
            match dec {
                Value::Double(d) if special.is_nan() => assert!(d.is_nan()),
                Value::Double(d) => assert_eq!(d, special),
                other => panic!("expected Double, got {other:?}"),
            }
        }
        Ok(())
    }

    #[test]
    fn decode_thrift_value_rejects_nesting_deeper_than_limit() {
        let build_nested = |depth: usize| {
            let mut val = serde_json::json!({ "t": "int", "v": 1 });
            for _ in 0..depth {
                val = serde_json::json!({ "t": "list", "v": [val] });
            }
            val
        };

        assert!(decode_thrift_value(&build_nested(MAX_THRIFT_DECODE_DEPTH)).is_ok());
        assert!(decode_thrift_value(&build_nested(MAX_THRIFT_DECODE_DEPTH + 1)).is_err());
    }

    #[test]
    fn raw_messages_cache_stays_bounded_at_cap() {
        let mut cache = HashMap::new();
        for i in 0..(MAX_RAW_MESSAGES_CACHE + 50) {
            cache_raw_message_locked(&mut cache, format!("msg_{i:06}"), Value::Int(i as i64));
        }
        assert_eq!(cache.len(), MAX_RAW_MESSAGES_CACHE);
        assert!(cache.contains_key(&format!("msg_{:06}", MAX_RAW_MESSAGES_CACHE + 49)));
    }

    #[test]
    fn parse_product_info_meta_skips_malformed_entries_and_validates_pkg_ids() {
        let json = r#"{
            "title": { "en": "Partial Pack" },
            "stickers": [
                { "width": 100 },
                { "id": 101 },
                { "id": "../evil" },
                { "id": "202" }
            ]
        }"#;
        let pack = parse_product_info_meta(json, "99", "Fallback", "1")
            .expect("valid stickers should survive malformed sibling entries");
        assert_eq!(pack.sticker_ids, vec!["101", "202"]);

        let candidates = extract_shop_pack_candidates(&tv!({
            "productList": [
                { "id": "../999", "name": "Bad" },
                { "id": "12345", "name": "Good", "latestVersion": 2 }
            ]
        }));
        assert_eq!(
            candidates,
            vec![("12345".to_string(), "Good".to_string(), "2".to_string())]
        );
    }
}
