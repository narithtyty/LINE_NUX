mod automation;
mod management;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use rusqlite::{params, Connection, OptionalExtension, Row};

use crate::domain::{
    extract_flex_plain_text, format_call_label, ChatMessage, ChatSummary, ChatType, MessageContent,
    MessageReaction, PendingText, ReactionKind, ReadReceipt, SearchHit,
};

const SCHEMA_SQL: &str = include_str!("schema.sql");
const FTS5_REBUILT_META_KEY: &str = "fts5_rebuilt_v1";
const POST_MIGRATION_TRIGGERS_SQL: &str = r#"
CREATE TRIGGER IF NOT EXISTS clear_unsent_bookmarks AFTER UPDATE OF is_unsent ON messages
WHEN new.is_unsent = 1
BEGIN
    DELETE FROM saved_messages WHERE message_id = new.id;
END;

CREATE TRIGGER IF NOT EXISTS clear_unsent_reminders AFTER UPDATE OF is_unsent ON messages
WHEN new.is_unsent = 1
BEGIN
    DELETE FROM automation_jobs WHERE kind = 'reminder' AND reference_id = new.id;
END;
"#;

/// Local SQLite persistence layer for chats, messages, contacts, metadata, and FTS5 search.
pub struct SqliteStore {
    conn: Connection,
}

impl SqliteStore {
    /// Open or create a SQLite database at `path` with WAL mode and schema applied.
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).with_context(|| {
                format!("failed to create database directory {}", parent.display())
            })?;
        }
        let conn = Connection::open(path)
            .with_context(|| format!("failed to open SQLite database at {}", path.display()))?;
        conn.busy_timeout(std::time::Duration::from_secs(5))
            .context("failed to configure SQLite busy_timeout")?;
        conn.pragma_update(None, "journal_mode", "WAL")
            .context("failed to enable WAL journal mode")?;
        conn.pragma_update(None, "synchronous", "NORMAL")
            .context("failed to configure synchronous=NORMAL")?;
        // Runtime tuning for responsive local search and chat history loading.
        // These are best-effort; older SQLite builds may ignore some of them.
        let _ = conn.pragma_update(None, "cache_size", -16000i64); // 16 MiB page cache
        let _ = conn.pragma_update(None, "temp_store", "MEMORY");
        let _ = conn.pragma_update(None, "mmap_size", 268_435_456i64); // 256 MiB mmap I/O
        let store = Self { conn };
        store.init_schema()?;
        Ok(store)
    }

    /// Open an isolated in-memory SQLite database (for unit tests).
    pub fn open_in_memory() -> Result<Self> {
        let conn =
            Connection::open_in_memory().context("failed to open in-memory SQLite database")?;
        let store = Self { conn };
        store.init_schema()?;
        Ok(store)
    }

    fn init_schema(&self) -> Result<()> {
        self.conn
            .execute_batch(SCHEMA_SQL)
            .context("failed to initialize SQLite schema")?;

        // Idempotent migrations for existing databases created before newer columns existed.
        let mut has_chat_muted = false;
        let mut has_chat_favorite = false;
        {
            let mut stmt = self
                .conn
                .prepare("PRAGMA table_info(chats)")
                .context("failed to inspect chats table schema")?;
            let rows = stmt.query_map([], |row| row.get::<_, String>(1))?;
            for col in rows {
                match col?.as_str() {
                    "is_muted" => has_chat_muted = true,
                    "is_favorite" => has_chat_favorite = true,
                    _ => {}
                }
            }
        }
        if !has_chat_muted {
            self.conn
                .execute(
                    "ALTER TABLE chats ADD COLUMN is_muted INTEGER NOT NULL DEFAULT 0",
                    [],
                )
                .context("failed to migrate chats table with is_muted column")?;
        }
        if !has_chat_favorite {
            self.conn
                .execute(
                    "ALTER TABLE chats ADD COLUMN is_favorite INTEGER NOT NULL DEFAULT 0",
                    [],
                )
                .context("failed to migrate chats table with is_favorite column")?;
        }

        let mut has_extra_json = false;
        let mut has_reply_to = false;
        let mut has_is_unsent = false;
        {
            let mut stmt = self
                .conn
                .prepare("PRAGMA table_info(messages)")
                .context("failed to inspect messages table schema")?;
            let rows = stmt.query_map([], |row| row.get::<_, String>(1))?;
            for col in rows {
                match col?.as_str() {
                    "extra_json" => has_extra_json = true,
                    "reply_to_message_id" => has_reply_to = true,
                    "is_unsent" => has_is_unsent = true,
                    _ => {}
                }
            }
        }
        if !has_extra_json {
            self.conn
                .execute("ALTER TABLE messages ADD COLUMN extra_json TEXT", [])
                .context("failed to migrate messages table with extra_json column")?;
        }
        if !has_reply_to {
            self.conn
                .execute(
                    "ALTER TABLE messages ADD COLUMN reply_to_message_id TEXT",
                    [],
                )
                .context("failed to migrate messages table with reply_to_message_id column")?;
        }
        if !has_is_unsent {
            self.conn
                .execute(
                    "ALTER TABLE messages ADD COLUMN is_unsent INTEGER NOT NULL DEFAULT 0",
                    [],
                )
                .context("failed to migrate messages table with is_unsent column")?;
        }

        // Create triggers referencing migrated columns (`is_unsent`) only after ALTER TABLE migrations succeed.
        self.conn
            .execute_batch(POST_MIGRATION_TRIGGERS_SQL)
            .context("failed to initialize post-migration SQLite triggers")?;

        // One-time FTS5 rebuild for databases upgraded from schemas without trigram FTS5 rows.
        if self.get_meta(FTS5_REBUILT_META_KEY)?.is_none() {
            let has_messages: bool = self.conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM messages)",
                [],
                |row| row.get(0),
            )?;
            if has_messages {
                self.conn
                    .execute("INSERT INTO messages_fts(messages_fts) VALUES ('rebuild')", [])
                    .context("failed to rebuild FTS5 index during schema migration")?;
            }
            self.set_meta(FTS5_REBUILT_META_KEY, "1")?;
        }

        Ok(())
    }

    /// Insert or update a single chat summary.
    pub fn upsert_chat(&self, chat: &ChatSummary) -> Result<()> {
        upsert_chat_with_conn(&self.conn, chat)
    }

    /// Insert or update a batch of chat summaries atomically.
    pub fn upsert_chats(&mut self, chats: &[ChatSummary]) -> Result<()> {
        let tx = self.conn.transaction()?;
        for chat in chats {
            upsert_chat_with_conn(&tx, chat)?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Return all chats ordered with favorite/pinned chats first, then most recent timestamp descending.
    pub fn list_chats(&self) -> Result<Vec<ChatSummary>> {
        let mut stmt = self.conn.prepare(
            "SELECT chat_mid, name, chat_type, avatar_url, avatar_local_path,
                    last_message_preview, last_message_at, unread_count, is_e2ee_enabled,
                    is_muted, is_favorite
             FROM chats
             ORDER BY is_favorite DESC, last_message_at DESC, chat_mid ASC",
        )?;

        let rows = stmt.query_map([], map_chat_row)?;

        let mut chats = Vec::new();
        for row in rows {
            chats.push(row?);
        }
        Ok(chats)
    }

    /// Look up a single chat summary by `chat_mid`.
    pub fn get_chat(&self, chat_mid: &str) -> Result<Option<ChatSummary>> {
        self.conn
            .query_row(
                "SELECT chat_mid, name, chat_type, avatar_url, avatar_local_path,
                        last_message_preview, last_message_at, unread_count, is_e2ee_enabled,
                        is_muted, is_favorite
                 FROM chats
                 WHERE chat_mid = ?1",
                params![chat_mid],
                map_chat_row,
            )
            .optional()
            .map_err(Into::into)
    }

    /// Update the local muted notification flag for `chat_mid`.
    pub fn set_chat_muted(&self, chat_mid: &str, muted: bool) -> Result<()> {
        self.conn.execute(
            "UPDATE chats SET is_muted = ?1 WHERE chat_mid = ?2",
            params![i64::from(muted), chat_mid],
        )?;
        Ok(())
    }

    /// Update the local favorite/pinned flag for `chat_mid`.
    pub fn set_chat_favorite(&self, chat_mid: &str, favorite: bool) -> Result<()> {
        self.conn.execute(
            "UPDATE chats SET is_favorite = ?1 WHERE chat_mid = ?2",
            params![i64::from(favorite), chat_mid],
        )?;
        Ok(())
    }

    /// Increment unread count for a chat by 1.
    pub fn increment_unread(&self, chat_mid: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE chats SET unread_count = unread_count + 1 WHERE chat_mid = ?1",
            params![chat_mid],
        )?;
        Ok(())
    }

    /// Reset unread count for a chat to 0.
    pub fn mark_chat_read(&self, chat_mid: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE chats SET unread_count = 0 WHERE chat_mid = ?1",
            params![chat_mid],
        )?;
        Ok(())
    }

    /// Look up the display name for a stored chat by `chat_mid`.
    pub fn get_chat_name(&self, chat_mid: &str) -> Result<Option<String>> {
        self.conn
            .query_row(
                "SELECT NULLIF(name, '') FROM chats WHERE chat_mid = ?1",
                params![chat_mid],
                |row| row.get(0),
            )
            .optional()
            .map_err(Into::into)
            .map(Option::flatten)
    }

    /// Return `(unread_count, latest_message_id)` for a stored chat.
    pub fn get_chat_unread_and_latest_message_id(
        &self,
        chat_mid: &str,
    ) -> Result<(u32, Option<String>)> {
        let unread_raw: i64 = self
            .conn
            .query_row(
                "SELECT unread_count FROM chats WHERE chat_mid = ?1",
                params![chat_mid],
                |row| row.get(0),
            )
            .optional()?
            .unwrap_or(0);
        let latest_id: Option<String> = self
            .conn
            .query_row(
                "SELECT id FROM messages WHERE chat_mid = ?1 ORDER BY created_at DESC, id DESC LIMIT 1",
                params![chat_mid],
                |row| row.get(0),
            )
            .optional()?;
        Ok((
            u32::try_from(unread_raw.max(0)).unwrap_or(u32::MAX),
            latest_id,
        ))
    }

    /// Insert or update a single read receipt watermark for `(chat_mid, reader_mid)`.
    pub fn upsert_read_receipt(&self, receipt: &ReadReceipt) -> Result<()> {
        upsert_read_receipt_with_conn(&self.conn, receipt)
    }

    /// Insert or update a batch of read receipts atomically.
    pub fn upsert_read_receipts(&mut self, receipts: &[ReadReceipt]) -> Result<()> {
        let tx = self.conn.transaction()?;
        for receipt in receipts {
            upsert_read_receipt_with_conn(&tx, receipt)?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Return all persisted read receipts for `chat_mid`, ordered by `reader_mid`.
    pub fn list_read_receipts(&self, chat_mid: &str) -> Result<Vec<ReadReceipt>> {
        let mut stmt = self.conn.prepare(
            "SELECT chat_mid, reader_mid, last_read_message_id, read_at
             FROM read_receipts
             WHERE chat_mid = ?1
             ORDER BY reader_mid ASC",
        )?;
        let rows = stmt.query_map(params![chat_mid], |row| {
            Ok(ReadReceipt {
                chat_mid: row.get(0)?,
                reader_mid: row.get(1)?,
                last_read_message_id: row.get(2)?,
                read_at: row.get(3)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Insert or update a single message atomically (idempotent on `id`).
    pub fn upsert_message(&mut self, msg: &ChatMessage) -> Result<()> {
        let tx = self.conn.transaction()?;
        upsert_message_with_conn(&tx, msg)?;
        tx.commit()?;
        Ok(())
    }

    /// Insert or update a batch of messages atomically (idempotent on `id`).
    pub fn upsert_messages(&mut self, messages: &[ChatMessage]) -> Result<()> {
        let tx = self.conn.transaction()?;
        for msg in messages {
            upsert_message_with_conn(&tx, msg)?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Look up a single stored message by its primary `id`.
    pub fn get_message_by_id(&self, message_id: &str) -> Result<Option<ChatMessage>> {
        let mut msg = self
            .conn
            .query_row(
                "SELECT id, chat_mid, sender_mid, sender_name, is_outgoing,
                        content_type, text_body, media_local_path,
                        sticker_package_id, sticker_id, created_at, is_e2ee, extra_json,
                        reply_to_message_id, is_unsent
                 FROM messages
                 WHERE id = ?1",
                params![message_id],
                map_message_row,
            )
            .optional()?;
        if let Some(m) = msg.as_mut() {
            m.reactions = self.list_message_reactions(&m.id)?;
        }
        Ok(msg)
    }

    /// Look up the parent `chat_mid` for a stored message by `message_id`.
    pub fn get_message_chat_mid(&self, message_id: &str) -> Result<Option<String>> {
        self.conn
            .query_row(
                "SELECT chat_mid FROM messages WHERE id = ?1",
                params![message_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(Into::into)
    }

    /// Atomically mark a message as unsent inside a single SQLite transaction,
    /// stripping its searchable text/extra payload, local media path, reactions,
    /// and raw media cache, and updating the parent chat's preview if it was the
    /// latest message in that chat.
    ///
    /// Returns `(Some(chat_mid), removed_media_paths)` if the message existed locally,
    /// where `removed_media_paths` contains any previously stored `media_local_path`
    /// and `extra_json["preview_local_path"]` for asynchronous disk cleanup.
    pub fn mark_message_unsent_returning_media_paths(
        &mut self,
        message_id: &str,
    ) -> Result<(Option<String>, Vec<PathBuf>)> {
        let tx = self.conn.transaction()?;
        let row: Option<(String, Option<String>, Option<String>)> = tx
            .query_row(
                "SELECT chat_mid, media_local_path, extra_json FROM messages WHERE id = ?1",
                params![message_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        let Some((chat_mid, media_local_path, extra_json)) = row else {
            return Ok((None, Vec::new()));
        };

        let mut media_paths = Vec::new();
        if let Some(p) = media_local_path.filter(|s| !s.trim().is_empty()) {
            media_paths.push(PathBuf::from(p));
        }
        if let Some(preview_p) = extra_json
            .as_deref()
            .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok())
            .and_then(|v| {
                v.get("preview_local_path")
                    .and_then(serde_json::Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .map(PathBuf::from)
            })
        {
            media_paths.push(preview_p);
        }

        tx.execute(
            "UPDATE messages
             SET is_unsent = 1, text_body = '', extra_json = NULL, media_local_path = NULL
             WHERE id = ?1",
            params![message_id],
        )?;
        tx.execute(
            "DELETE FROM message_reactions WHERE message_id = ?1",
            params![message_id],
        )?;
        tx.execute(
            "DELETE FROM media_raw_cache WHERE message_id = ?1",
            params![message_id],
        )?;

        let latest_id: Option<String> = tx
            .query_row(
                "SELECT id FROM messages
                 WHERE chat_mid = ?1
                 ORDER BY created_at DESC, id DESC
                 LIMIT 1",
                params![chat_mid],
                |row| row.get(0),
            )
            .optional()?;

        if latest_id.as_deref() == Some(message_id) {
            tx.execute(
                "UPDATE chats
                 SET last_message_preview = 'ยกเลิกข้อความแล้ว'
                 WHERE chat_mid = ?1",
                params![chat_mid],
            )?;
        }

        tx.commit()?;
        Ok((Some(chat_mid), media_paths))
    }

    /// Mark a message as unsent, stripping its searchable text/extra payload and reactions,
    /// and updating the parent chat's preview if it was the latest message in that chat.
    ///
    /// Returns the parent `chat_mid` if the message existed locally.
    pub fn mark_message_unsent(&mut self, message_id: &str) -> Result<Option<String>> {
        Ok(self.mark_message_unsent_returning_media_paths(message_id)?.0)
    }

    /// Insert or update a user's reaction on `message_id`.
    pub fn upsert_message_reaction(
        &self,
        message_id: &str,
        reactor_mid: &str,
        kind: ReactionKind,
        updated_at: i64,
    ) -> Result<()> {
        if message_id.trim().is_empty() || reactor_mid.trim().is_empty() {
            return Ok(());
        }
        // Only persist if the target message exists (respecting foreign key constraint).
        if self.get_message_chat_mid(message_id)?.is_none() {
            return Ok(());
        }
        self.conn.execute(
            "INSERT INTO message_reactions (message_id, reactor_mid, reaction_type, updated_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(message_id, reactor_mid) DO UPDATE SET
                 reaction_type = excluded.reaction_type,
                 updated_at = excluded.updated_at",
            params![message_id, reactor_mid, kind.as_str(), updated_at],
        )?;
        Ok(())
    }

    /// Remove a user's reaction from `message_id`.
    pub fn remove_message_reaction(&self, message_id: &str, reactor_mid: &str) -> Result<()> {
        self.conn.execute(
            "DELETE FROM message_reactions WHERE message_id = ?1 AND reactor_mid = ?2",
            params![message_id, reactor_mid],
        )?;
        Ok(())
    }

    /// Return all persisted reactions for `message_id`.
    pub fn list_message_reactions(&self, message_id: &str) -> Result<Vec<MessageReaction>> {
        let mut stmt = self.conn.prepare(
            "SELECT reactor_mid, reaction_type
             FROM message_reactions
             WHERE message_id = ?1
             ORDER BY updated_at ASC, reactor_mid ASC",
        )?;
        let rows = stmt.query_map(params![message_id], |row| {
            let reactor_mid: String = row.get(0)?;
            let raw_kind: String = row.get(1)?;
            Ok((reactor_mid, raw_kind))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (reactor_mid, raw_kind) = row?;
            if let Some(kind) = ReactionKind::from_str_lossy(&raw_kind) {
                out.push(MessageReaction { reactor_mid, kind });
            }
        }
        Ok(out)
    }

    /// Fetch up to `limit` messages for `chat_mid` older than `before_ts` (if given),
    /// returned in chronological ASC order for UI timeline rendering.
    pub fn list_messages_paged(
        &self,
        chat_mid: &str,
        before_ts: Option<i64>,
        limit: usize,
    ) -> Result<Vec<ChatMessage>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);

        let mut messages = match before_ts {
            Some(ts) => {
                let mut stmt = self.conn.prepare(
                    "SELECT id, chat_mid, sender_mid, sender_name, is_outgoing,
                            content_type, text_body, media_local_path,
                            sticker_package_id, sticker_id, created_at, is_e2ee, extra_json,
                            reply_to_message_id, is_unsent
                     FROM messages
                     WHERE chat_mid = ?1 AND created_at < ?2
                     ORDER BY created_at DESC, id DESC
                     LIMIT ?3",
                )?;
                let rows = stmt.query_map(params![chat_mid, ts, limit_i64], map_message_row)?;
                let mut out = Vec::new();
                for row in rows {
                    out.push(row?);
                }
                out
            }
            None => {
                let mut stmt = self.conn.prepare(
                    "SELECT id, chat_mid, sender_mid, sender_name, is_outgoing,
                            content_type, text_body, media_local_path,
                            sticker_package_id, sticker_id, created_at, is_e2ee, extra_json,
                            reply_to_message_id, is_unsent
                     FROM messages
                     WHERE chat_mid = ?1
                     ORDER BY created_at DESC, id DESC
                     LIMIT ?2",
                )?;
                let rows = stmt.query_map(params![chat_mid, limit_i64], map_message_row)?;
                let mut out = Vec::new();
                for row in rows {
                    out.push(row?);
                }
                out
            }
        };

        messages.reverse();
        for msg in &mut messages {
            msg.reactions = self.list_message_reactions(&msg.id)?;
        }
        Ok(messages)
    }

    /// Record the cached local file path for a downloaded media message (ignored if unsent).
    pub fn update_media_local_path(&self, message_id: &str, path: &Path) -> Result<()> {
        let path_str = path.to_string_lossy();
        self.conn.execute(
            "UPDATE messages SET media_local_path = ?1 WHERE id = ?2 AND is_unsent = 0",
            params![path_str.as_ref(), message_id],
        )?;
        Ok(())
    }

    /// Record the cached video thumbnail preview path inside `extra_json` for `message_id` (ignored if unsent).
    pub fn update_video_preview_path(&self, message_id: &str, preview_path: &Path) -> Result<()> {
        let existing_raw: Option<String> = self
            .conn
            .query_row(
                "SELECT extra_json FROM messages WHERE id = ?1 AND is_unsent = 0",
                params![message_id],
                |row| row.get(0),
            )
            .optional()?
            .flatten();

        let mut obj = existing_raw
            .as_deref()
            .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok())
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default();

        obj.insert(
            "preview_local_path".to_string(),
            serde_json::Value::String(preview_path.to_string_lossy().into_owned()),
        );
        let serialized = serde_json::Value::Object(obj).to_string();

        self.conn.execute(
            "UPDATE messages SET extra_json = ?1 WHERE id = ?2 AND is_unsent = 0",
            params![serialized, message_id],
        )?;
        Ok(())
    }

    /// Record the cached local avatar file path for a chat.
    pub fn update_avatar_local_path(&self, chat_mid: &str, path: &Path) -> Result<()> {
        let path_str = path.to_string_lossy();
        self.conn.execute(
            "UPDATE chats SET avatar_local_path = ?1 WHERE chat_mid = ?2",
            params![path_str.as_ref(), chat_mid],
        )?;
        Ok(())
    }

    /// Persist serialized raw Thrift metadata for a media message (used for E2EE downloads across restarts).
    /// Silently ignores messages that are already marked as unsent.
    pub fn upsert_raw_media_meta(&self, message_id: &str, raw_json: &str) -> Result<()> {
        if message_id.trim().is_empty() || raw_json.trim().is_empty() {
            return Ok(());
        }
        self.conn.execute(
            "INSERT INTO media_raw_cache (message_id, raw_json)
             SELECT ?1, ?2
             WHERE NOT EXISTS (
                 SELECT 1 FROM messages WHERE id = ?1 AND is_unsent = 1
             )
             ON CONFLICT(message_id) DO UPDATE SET raw_json = excluded.raw_json",
            params![message_id, raw_json],
        )?;
        Ok(())
    }

    /// Retrieve persisted raw Thrift metadata for a media message if available.
    pub fn get_raw_media_meta(&self, message_id: &str) -> Result<Option<String>> {
        self.conn
            .query_row(
                "SELECT raw_json FROM media_raw_cache WHERE message_id = ?1",
                params![message_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(Into::into)
    }

    /// Clear all persisted local cache paths (media files, avatars, and video previews)
    /// while preserving unrelated metadata in `extra_json` (e.g. `duration_ms`, `file_name`, `file_size`).
    pub fn clear_all_media_paths(&mut self) -> Result<()> {
        let tx = self.conn.transaction()?;
        tx.execute(
            "UPDATE messages SET media_local_path = NULL WHERE media_local_path IS NOT NULL",
            [],
        )?;
        tx.execute(
            "UPDATE chats SET avatar_local_path = NULL WHERE avatar_local_path IS NOT NULL",
            [],
        )?;

        let rows: Vec<(String, String)> = {
            let mut stmt = tx.prepare(
                "SELECT id, extra_json FROM messages
                 WHERE extra_json IS NOT NULL AND extra_json LIKE '%preview_local_path%'",
            )?;
            let mapped = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
            let mut out = Vec::new();
            for item in mapped {
                out.push(item?);
            }
            out
        };

        for (id, raw) in rows {
            let Ok(mut val) = serde_json::from_str::<serde_json::Value>(&raw) else {
                continue;
            };
            if let Some(obj) = val.as_object_mut() {
                if obj.remove("preview_local_path").is_some() {
                    let next: Option<String> = if obj.is_empty() {
                        None
                    } else {
                        Some(serde_json::Value::Object(obj.clone()).to_string())
                    };
                    tx.execute(
                        "UPDATE messages SET extra_json = ?1 WHERE id = ?2",
                        params![next, id],
                    )?;
                }
            }
        }

        tx.commit()?;
        Ok(())
    }

    /// Insert or update a contact display name and optional avatar path.
    pub fn upsert_contact(
        &self,
        mid: &str,
        display_name: &str,
        picture_path: Option<&str>,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO contacts (mid, display_name, picture_path)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(mid) DO UPDATE SET
                 display_name = excluded.display_name,
                 picture_path = COALESCE(excluded.picture_path, contacts.picture_path)",
            params![mid, display_name, picture_path],
        )?;
        Ok(())
    }

    /// Look up a cached contact display name by MID.
    pub fn get_contact_name(&self, mid: &str) -> Result<Option<String>> {
        self.conn
            .query_row(
                "SELECT display_name FROM contacts WHERE mid = ?1",
                params![mid],
                |row| row.get(0),
            )
            .optional()
            .map_err(Into::into)
    }

    /// Full-text search across stored messages. Uses FTS5 `trigram` for queries of
    /// 3+ Unicode characters (enabling Thai substring search without word spaces)
    /// and falls back to `LIKE` for shorter 1-2 character queries.
    pub fn search_messages(&self, query: &str, limit: usize) -> Result<Vec<SearchHit>> {
        let trimmed = query.trim();
        if trimmed.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);

        if trimmed.chars().count() >= 3 {
            let fts_query = format!("\"{}\"", trimmed.replace('"', "\"\""));
            let mut stmt = self.conn.prepare(
                "SELECT m.id, m.chat_mid, COALESCE(NULLIF(c.name, ''), m.chat_mid),
                        m.text_body, m.created_at
                 FROM messages_fts
                 JOIN messages m ON m.rowid = messages_fts.rowid
                 LEFT JOIN chats c ON c.chat_mid = m.chat_mid
                 WHERE messages_fts MATCH ?1
                 ORDER BY m.created_at DESC, m.id DESC
                 LIMIT ?2",
            )?;
            let rows = stmt.query_map(params![fts_query, limit_i64], |row| {
                let text_body: String = row.get(3)?;
                Ok(SearchHit {
                    message_id: row.get(0)?,
                    chat_mid: row.get(1)?,
                    chat_name: row.get(2)?,
                    snippet: build_snippet(&text_body, trimmed, 80),
                    created_at: row.get(4)?,
                })
            })?;
            let mut hits = Vec::new();
            for row in rows {
                hits.push(row?);
            }
            Ok(hits)
        } else {
            let escaped = escape_like(trimmed);
            let pattern = format!("%{escaped}%");
            let mut stmt = self.conn.prepare(
                "SELECT m.id, m.chat_mid, COALESCE(NULLIF(c.name, ''), m.chat_mid),
                        m.text_body, m.created_at
                 FROM messages m
                 LEFT JOIN chats c ON c.chat_mid = m.chat_mid
                 WHERE m.text_body LIKE ?1 ESCAPE '\\'
                 ORDER BY m.created_at DESC, m.id DESC
                 LIMIT ?2",
            )?;
            let rows = stmt.query_map(params![pattern, limit_i64], |row| {
                let text_body: String = row.get(3)?;
                Ok(SearchHit {
                    message_id: row.get(0)?,
                    chat_mid: row.get(1)?,
                    chat_name: row.get(2)?,
                    snippet: build_snippet(&text_body, trimmed, 80),
                    created_at: row.get(4)?,
                })
            })?;
            let mut hits = Vec::new();
            for row in rows {
                hits.push(row?);
            }
            Ok(hits)
        }
    }

    /// Store a key/value metadata entry.
    pub fn set_meta(&self, key: &str, value: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO app_meta (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    /// Read a key/value metadata entry.
    pub fn get_meta(&self, key: &str) -> Result<Option<String>> {
        self.conn
            .query_row(
                "SELECT value FROM app_meta WHERE key = ?1",
                params![key],
                |row| row.get(0),
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn chat_tools(&self, account: &str) -> Result<crate::domain::ChatTools> {
        match self.get_meta(&format!("chat_tools_v1:{account}"))? {
            Some(data) => Ok(serde_json::from_str(&data)?),
            None => Ok(Default::default()),
        }
    }

    pub fn save_chat_tools(&self, account: &str, tools: &crate::domain::ChatTools) -> Result<()> {
        self.set_meta(
            &format!("chat_tools_v1:{account}"),
            &serde_json::to_string(tools)?,
        )
    }

    pub fn set_saved_message(&self, account: &str, id: &str, saved: bool) -> Result<()> {
        if saved {
            let changed = self.conn.execute(
                "INSERT INTO saved_messages(account,message_id)
                 SELECT ?1,id FROM messages WHERE id=?2 AND is_unsent=0
                 ON CONFLICT(account,message_id) DO UPDATE SET message_id=excluded.message_id",
                params![account, id],
            )?;
            anyhow::ensure!(changed > 0, "ไม่พบข้อความต้นฉบับ");
        } else {
            self.conn.execute(
                "DELETE FROM saved_messages WHERE account=?1 AND message_id=?2",
                params![account, id],
            )?;
        }
        Ok(())
    }

    pub fn saved_messages(&self, account: &str) -> Result<Vec<SearchHit>> {
        let mut stmt = self.conn.prepare(
            "SELECT m.id, m.chat_mid, COALESCE(NULLIF(c.name, ''), m.chat_mid),
                    m.text_body, m.created_at, m.content_type
             FROM saved_messages s JOIN messages m ON s.message_id=m.id
             LEFT JOIN chats c ON m.chat_mid=c.chat_mid
             WHERE s.account=?1 AND m.is_unsent=0 ORDER BY s.rowid DESC",
        )?;
        let hits = stmt.query_map([account], |row| {
            let text: String = row.get(3)?;
            Ok(SearchHit {
                message_id: row.get(0)?,
                chat_mid: row.get(1)?,
                chat_name: row.get(2)?,
                snippet: if text.is_empty() {
                    format!("[{}]", row.get::<_, String>(5)?)
                } else {
                    text.chars().take(160).collect()
                },
                created_at: row.get(4)?,
            })
        })?;
        Ok(hits.collect::<rusqlite::Result<_>>()?)
    }

    pub fn save_draft(&self, account: &str, mid: &str, text: &str) -> Result<()> {
        if text.is_empty() {
            self.conn.execute(
                "DELETE FROM chat_drafts WHERE account=?1 AND chat_mid=?2",
                params![account, mid],
            )?;
        } else {
            self.conn.execute(
                "INSERT OR REPLACE INTO chat_drafts VALUES (?1,?2,?3)",
                params![account, mid, text],
            )?;
        }
        Ok(())
    }

    pub fn drafts(&self, account: &str) -> Result<Vec<(String, String)>> {
        let mut stmt = self
            .conn
            .prepare("SELECT chat_mid, body FROM chat_drafts WHERE account=?1")?;
        let rows = stmt.query_map([account], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn enqueue_text(
        &mut self,
        account: &str,
        mid: &str,
        text: &str,
        reply: Option<&str>,
    ) -> Result<PendingText> {
        let tx = self.conn.transaction()?;
        tx.execute(
            "INSERT INTO text_outbox(account,chat_mid,body,reply_id) VALUES (?1,?2,?3,?4)",
            params![account, mid, text, reply],
        )?;
        let id = tx.last_insert_rowid();
        tx.execute(
            "DELETE FROM chat_drafts WHERE account=?1 AND chat_mid=?2",
            params![account, mid],
        )?;
        tx.commit()?;
        Ok(PendingText {
            id,
            chat_mid: mid.into(),
            text: text.into(),
            reply_to_message_id: reply.map(str::to_owned),
            sending: true,
        })
    }

    pub fn recover_outbox(&self, account: &str) -> Result<Vec<PendingText>> {
        // An interrupted RPC has an unknown outcome. Never resend it automatically.
        self.conn.execute(
            "UPDATE text_outbox SET sending=0 WHERE account=?1",
            [account],
        )?;
        let mut stmt = self.conn.prepare(
            "SELECT id,chat_mid,body,reply_id FROM text_outbox WHERE account=?1 ORDER BY id",
        )?;
        let rows = stmt.query_map([account], |r| {
            Ok(PendingText {
                id: r.get(0)?,
                chat_mid: r.get(1)?,
                text: r.get(2)?,
                reply_to_message_id: r.get(3)?,
                sending: false,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn claim_retry(&self, account: &str, id: i64) -> Result<Option<PendingText>> {
        Ok(self.conn.query_row("UPDATE text_outbox SET sending=1 WHERE account=?1 AND id=?2 AND sending=0 RETURNING chat_mid,body,reply_id",
            params![account,id], |r| Ok(PendingText {id, chat_mid:r.get(0)?, text:r.get(1)?, reply_to_message_id:r.get(2)?, sending:true})).optional()?)
    }

    pub fn release_text(&self, account: &str, id: i64) -> Result<()> {
        self.conn.execute(
            "UPDATE text_outbox SET sending=0 WHERE account=?1 AND id=?2",
            params![account, id],
        )?;
        Ok(())
    }

    pub fn remove_text(&self, account: &str, id: i64, confirmed: bool) -> Result<bool> {
        Ok(self.conn.execute(
            "DELETE FROM text_outbox WHERE account=?1 AND id=?2 AND (sending=0 OR ?3)",
            params![account, id, confirmed],
        )? > 0)
    }

    pub fn message_context(&self, mid: &str, id: &str) -> Result<Vec<ChatMessage>> {
        let Some(target) = self
            .get_message_by_id(id)?
            .filter(|m| m.chat_mid == mid && !m.is_unsent)
        else {
            return Ok(Vec::new());
        };
        // Use the ID to disambiguate messages sharing a timestamp.
        let mut stmt = self.conn.prepare(
            "WITH nearby AS (
                SELECT id FROM (SELECT id FROM messages WHERE chat_mid=?1 AND (created_at,id)<(?2,?3)
                    ORDER BY created_at DESC,id DESC LIMIT 20)
                UNION ALL
                SELECT id FROM (SELECT id FROM messages WHERE chat_mid=?1 AND (created_at,id)>=(?2,?3)
                    ORDER BY created_at,id LIMIT 21)
            )
            SELECT id,chat_mid,sender_mid,sender_name,is_outgoing,content_type,text_body,media_local_path,
                   sticker_package_id,sticker_id,created_at,is_e2ee,extra_json,reply_to_message_id,is_unsent
            FROM messages WHERE id IN nearby ORDER BY created_at,id")?;
        let rows = stmt.query_map(params![mid, target.created_at, id], map_message_row)?;
        let mut messages = rows.collect::<rusqlite::Result<Vec<_>>>()?;
        for msg in &mut messages {
            msg.reactions = self.list_message_reactions(&msg.id)?;
        }
        Ok(messages)
    }

    /// Only reuse a legacy database when its account evidence is unambiguous.
    pub(crate) fn bind_legacy_owner(&mut self, mid: &str) -> Result<bool> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute("CREATE TABLE IF NOT EXISTS legacy_owner (id INTEGER PRIMARY KEY CHECK(id=1), mid TEXT NOT NULL)", [])?;
        let owner: Option<String> = tx
            .query_row("SELECT mid FROM legacy_owner WHERE id=1", [], |r| r.get(0))
            .optional()?;
        if let Some(owner) = owner {
            return Ok(owner == mid);
        }
        let (owners, matched): (i64,bool) = tx.query_row(
            "SELECT count(*), coalesce(max(account=?1),0) FROM (
                SELECT account FROM chat_drafts UNION SELECT account FROM text_outbox
                UNION SELECT account FROM saved_messages UNION SELECT account FROM automation_jobs
                UNION SELECT account FROM reply_cooldowns UNION SELECT sender_mid FROM messages WHERE is_outgoing=1
                UNION SELECT substr(key,instr(key,':')+1) FROM app_meta
                    WHERE key GLOB 'chat_tools_v1:*' OR key GLOB 'automation_v1:*'
            )", [mid], |row| Ok((row.get(0)?,row.get(1)?)))?;
        if owners != 1 || !matched {
            return Ok(false);
        }
        tx.execute("INSERT INTO legacy_owner VALUES(1,?1)", [mid])?;
        tx.commit()?;
        Ok(true)
    }

    /// Clear account content on logout while preserving any legacy owner binding.
    pub fn clear_all(&mut self) -> Result<()> {
        let tx = self.conn.transaction()?;
        tx.execute("DELETE FROM automation_jobs", [])?;
        tx.execute("DELETE FROM reply_cooldowns", [])?;
        tx.execute("DELETE FROM chat_drafts", [])?;
        tx.execute("DELETE FROM text_outbox", [])?;
        tx.execute("DELETE FROM message_reactions", [])?;
        tx.execute("DELETE FROM read_receipts", [])?;
        tx.execute("DELETE FROM media_raw_cache", [])?;
        tx.execute("DELETE FROM messages", [])?;
        tx.execute("DELETE FROM chats", [])?;
        tx.execute("DELETE FROM contacts", [])?;
        tx.execute("DELETE FROM app_meta", [])?;
        tx.commit()?;
        Ok(())
    }
}

fn infer_chat_type_str(chat_mid: &str) -> &'static str {
    if chat_mid.starts_with('c') {
        "group"
    } else if chat_mid.starts_with('r') {
        "room"
    } else {
        "user"
    }
}

fn is_newer_read_receipt(
    new_id: &str,
    new_read_at: i64,
    old_id: &str,
    old_read_at: i64,
) -> bool {
    match (new_id.parse::<i64>(), old_id.parse::<i64>()) {
        (Ok(new_num), Ok(old_num)) => {
            new_num > old_num || (new_num == old_num && new_read_at > old_read_at)
        }
        _ => new_read_at >= old_read_at,
    }
}

fn upsert_read_receipt_with_conn(conn: &Connection, receipt: &ReadReceipt) -> Result<()> {
    if receipt.chat_mid.trim().is_empty()
        || receipt.reader_mid.trim().is_empty()
        || receipt.last_read_message_id.trim().is_empty()
    {
        return Ok(());
    }
    let existing: Option<(String, i64)> = conn
        .query_row(
            "SELECT last_read_message_id, read_at
             FROM read_receipts
             WHERE chat_mid = ?1 AND reader_mid = ?2",
            params![receipt.chat_mid, receipt.reader_mid],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    if let Some((old_id, old_read_at)) = existing {
        if !is_newer_read_receipt(
            &receipt.last_read_message_id,
            receipt.read_at,
            &old_id,
            old_read_at,
        ) {
            return Ok(());
        }
    }
    let inferred_type = infer_chat_type_str(&receipt.chat_mid);
    conn.execute(
        "INSERT OR IGNORE INTO chats (
             chat_mid, name, chat_type, last_message_preview, last_message_at,
             unread_count, is_e2ee_enabled
         )
         VALUES (?1, ?1, ?2, '', 0, 0, 0)",
        params![receipt.chat_mid, inferred_type],
    )?;
    conn.execute(
        "INSERT INTO read_receipts (chat_mid, reader_mid, last_read_message_id, read_at)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(chat_mid, reader_mid) DO UPDATE SET
             last_read_message_id = excluded.last_read_message_id,
             read_at = excluded.read_at",
        params![
            receipt.chat_mid,
            receipt.reader_mid,
            receipt.last_read_message_id,
            receipt.read_at,
        ],
    )?;
    Ok(())
}

fn map_chat_row(row: &Row<'_>) -> rusqlite::Result<ChatSummary> {
    let chat_type_raw: String = row.get(2)?;
    let avatar_local_raw: Option<String> = row.get(4)?;
    let unread_raw: i64 = row.get(7)?;
    let e2ee_raw: i64 = row.get(8)?;
    let muted_raw: i64 = row.get(9)?;
    let favorite_raw: i64 = row.get(10)?;

    Ok(ChatSummary {
        chat_mid: row.get(0)?,
        name: row.get(1)?,
        chat_type: ChatType::from_str_lossy(&chat_type_raw),
        avatar_url: row.get(3)?,
        avatar_local_path: avatar_local_raw.map(PathBuf::from),
        last_message_preview: row.get(5)?,
        last_message_at: row.get(6)?,
        unread_count: u32::try_from(unread_raw.max(0)).unwrap_or(u32::MAX),
        is_e2ee_enabled: e2ee_raw != 0,
        is_muted: muted_raw != 0,
        is_favorite: favorite_raw != 0,
    })
}

fn upsert_chat_with_conn(conn: &Connection, chat: &ChatSummary) -> Result<()> {
    let avatar_local_str = chat
        .avatar_local_path
        .as_ref()
        .map(|p| p.to_string_lossy().into_owned());
    conn.execute(
        "INSERT INTO chats (
             chat_mid, name, chat_type, avatar_url, avatar_local_path,
             last_message_preview, last_message_at, unread_count, is_e2ee_enabled,
             is_muted, is_favorite
         )
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
         ON CONFLICT(chat_mid) DO UPDATE SET
             name = CASE
                 WHEN excluded.name != '' AND excluded.name != excluded.chat_mid THEN excluded.name
                 WHEN chats.name = '' OR chats.name = chats.chat_mid THEN excluded.name
                 ELSE chats.name
             END,
             chat_type = excluded.chat_type,
             avatar_url = COALESCE(excluded.avatar_url, chats.avatar_url),
             avatar_local_path = COALESCE(excluded.avatar_local_path, chats.avatar_local_path),
             last_message_preview = CASE
                 WHEN excluded.last_message_at > chats.last_message_at
                 THEN excluded.last_message_preview
                 WHEN excluded.last_message_at = chats.last_message_at
                      AND chats.last_message_preview = 'ยกเลิกข้อความแล้ว'
                 THEN chats.last_message_preview
                 WHEN excluded.last_message_at = chats.last_message_at
                      AND excluded.last_message_preview = '[ไฟล์]'
                      AND chats.last_message_preview LIKE '[ไฟล์] %'
                 THEN chats.last_message_preview
                 WHEN excluded.last_message_at = chats.last_message_at
                 THEN excluded.last_message_preview
                 ELSE chats.last_message_preview
             END,
             last_message_at = MAX(chats.last_message_at, excluded.last_message_at),
             unread_count = excluded.unread_count,
             is_e2ee_enabled = MAX(chats.is_e2ee_enabled, excluded.is_e2ee_enabled),
             is_muted = excluded.is_muted,
             is_favorite = excluded.is_favorite",
        params![
            chat.chat_mid,
            chat.name,
            chat.chat_type.as_str(),
            chat.avatar_url,
            avatar_local_str,
            chat.last_message_preview,
            chat.last_message_at,
            i64::from(chat.unread_count),
            i64::from(chat.is_e2ee_enabled),
            i64::from(chat.is_muted),
            i64::from(chat.is_favorite),
        ],
    )?;
    Ok(())
}

fn upsert_message_with_conn(conn: &Connection, msg: &ChatMessage) -> Result<()> {
    // Ensure a parent chat row exists to satisfy foreign key integrity even if
    // a real-time message arrives before the chat list finishes syncing.
    let mut preview = msg.content.preview_text();
    let initial_chat_type = infer_chat_type_str(&msg.chat_mid);
    let initial_chat_name = if initial_chat_type == "user" {
        msg.sender_name
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(&msg.chat_mid)
    } else {
        &msg.chat_mid
    };
    conn.execute(
        "INSERT OR IGNORE INTO chats (
             chat_mid, name, chat_type, last_message_preview, last_message_at,
             unread_count, is_e2ee_enabled
         )
         VALUES (?1, ?2, ?3, ?4, ?5, 0, ?6)",
        params![
            msg.chat_mid,
            initial_chat_name,
            initial_chat_type,
            preview,
            msg.created_at,
            i64::from(msg.is_e2ee),
        ],
    )?;

    let content_type = msg.content.content_type_str();
    let (text_body, media_local_path, sticker_package_id, sticker_id, extra_json): (
        String,
        Option<String>,
        Option<&str>,
        Option<&str>,
        Option<String>,
    ) = match &msg.content {
        MessageContent::Text(text) => (text.clone(), None, None, None, None),
        MessageContent::Image { local_path, .. } => (
            String::new(),
            local_path.as_ref().map(|p| p.to_string_lossy().into_owned()),
            None,
            None,
            None,
        ),
        MessageContent::Sticker {
            package_id,
            sticker_id,
            local_path,
        } => (
            String::new(),
            local_path.as_ref().map(|p| p.to_string_lossy().into_owned()),
            Some(package_id.as_str()),
            Some(sticker_id.as_str()),
            None,
        ),
        MessageContent::Video {
            duration_ms,
            preview_local_path,
            local_path,
            ..
        } => {
            let effective_preview = preview_local_path
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned())
                .or_else(|| existing_video_preview_path(conn, &msg.id));
            let extra = serde_json::json!({
                "duration_ms": duration_ms,
                "preview_local_path": effective_preview,
            })
            .to_string();
            (
                String::new(),
                local_path.as_ref().map(|p| p.to_string_lossy().into_owned()),
                None,
                None,
                Some(extra),
            )
        }
        MessageContent::Audio {
            duration_ms,
            local_path,
            ..
        } => {
            let extra = serde_json::json!({
                "duration_ms": duration_ms,
            })
            .to_string();
            (
                String::new(),
                local_path.as_ref().map(|p| p.to_string_lossy().into_owned()),
                None,
                None,
                Some(extra),
            )
        }
        MessageContent::File {
            file_name,
            file_size,
            local_path,
            ..
        } => {
            let (effective_file_name, effective_file_size) =
                if file_name.trim().is_empty() || *file_size == 0 {
                    if let Some((old_name, old_size)) = existing_file_meta(conn, &msg.id) {
                        let name = if file_name.trim().is_empty() && !old_name.trim().is_empty() {
                            old_name
                        } else {
                            file_name.clone()
                        };
                        let size = if *file_size == 0 && old_size > 0 {
                            old_size
                        } else {
                            *file_size
                        };
                        (name, size)
                    } else {
                        (file_name.clone(), *file_size)
                    }
                } else {
                    (file_name.clone(), *file_size)
                };
            preview = MessageContent::File {
                message_id: msg.id.clone(),
                file_name: effective_file_name.clone(),
                file_size: effective_file_size,
                local_path: None,
            }
            .preview_text();
            let extra = serde_json::json!({
                "file_name": effective_file_name,
                "file_size": effective_file_size,
            })
            .to_string();
            (
                effective_file_name,
                local_path.as_ref().map(|p| p.to_string_lossy().into_owned()),
                None,
                None,
                Some(extra),
            )
        }
        MessageContent::Location {
            title,
            address,
            latitude,
            longitude,
        } => {
            let searchable = format!("{title} {address}").trim().to_string();
            let extra = serde_json::json!({
                "title": title,
                "address": address,
                "latitude": latitude,
                "longitude": longitude,
            })
            .to_string();
            (searchable, None, None, None, Some(extra))
        }
        MessageContent::Flex {
            alt_text,
            flex_json,
        } => {
            let searchable = extract_flex_plain_text(alt_text, flex_json);
            let extra = serde_json::json!({
                "alt_text": alt_text,
                "flex_json": flex_json,
            })
            .to_string();
            (searchable, None, None, None, Some(extra))
        }
        MessageContent::Call {
            is_video,
            is_group,
            status,
            duration_ms,
        } => {
            let label = format_call_label(*is_video, *is_group, status, *duration_ms);
            let extra = serde_json::json!({
                "is_video": is_video,
                "is_group": is_group,
                "status": status,
                "duration_ms": duration_ms,
            })
            .to_string();
            (label, None, None, None, Some(extra))
        }
        MessageContent::Contact { mid, display_name } => {
            let extra = serde_json::json!({
                "mid": mid,
                "display_name": display_name,
            })
            .to_string();
            (display_name.clone(), None, None, None, Some(extra))
        }
        MessageContent::ChatEvent { summary } => (summary.clone(), None, None, None, None),
        MessageContent::Unsupported(desc) => (desc.clone(), None, None, None, None),
    };

    let already_unsent = existing_is_unsent(conn, &msg.id);
    let effectively_unsent = msg.is_unsent || already_unsent;

    let effective_text_body = if effectively_unsent {
        String::new()
    } else {
        text_body
    };
    let effective_media_local_path = if effectively_unsent {
        None
    } else {
        media_local_path
    };
    let effective_extra_json = if effectively_unsent {
        None
    } else {
        extra_json
    };
    let effective_preview = if effectively_unsent {
        "ยกเลิกข้อความแล้ว".to_string()
    } else {
        preview
    };

    conn.execute(
        "INSERT INTO messages (
             id, chat_mid, sender_mid, sender_name, is_outgoing,
             content_type, text_body, media_local_path,
             sticker_package_id, sticker_id, extra_json,
             reply_to_message_id, is_unsent, created_at, is_e2ee
         )
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)
         ON CONFLICT(id) DO UPDATE SET
             chat_mid = excluded.chat_mid,
             sender_mid = excluded.sender_mid,
             sender_name = COALESCE(NULLIF(excluded.sender_name, ''), messages.sender_name),
             is_outgoing = excluded.is_outgoing,
             content_type = CASE
                 WHEN excluded.content_type = 'unsupported' AND messages.content_type != 'unsupported'
                 THEN messages.content_type
                 ELSE excluded.content_type
             END,
             text_body = CASE
                 WHEN messages.is_unsent != 0 OR excluded.is_unsent != 0 THEN ''
                 WHEN excluded.content_type = 'unsupported' AND messages.content_type != 'unsupported'
                 THEN messages.text_body
                 ELSE excluded.text_body
             END,
             media_local_path = CASE
                 WHEN messages.is_unsent != 0 OR excluded.is_unsent != 0 THEN NULL
                 ELSE COALESCE(excluded.media_local_path, messages.media_local_path)
             END,
             sticker_package_id = CASE
                 WHEN excluded.content_type = 'unsupported' AND messages.content_type != 'unsupported'
                 THEN messages.sticker_package_id
                 ELSE excluded.sticker_package_id
             END,
             sticker_id = CASE
                 WHEN excluded.content_type = 'unsupported' AND messages.content_type != 'unsupported'
                 THEN messages.sticker_id
                 ELSE excluded.sticker_id
             END,
             extra_json = CASE
                 WHEN messages.is_unsent != 0 OR excluded.is_unsent != 0 THEN NULL
                 WHEN excluded.content_type = 'unsupported' AND messages.content_type != 'unsupported'
                 THEN messages.extra_json
                 ELSE COALESCE(excluded.extra_json, messages.extra_json)
             END,
             reply_to_message_id = COALESCE(excluded.reply_to_message_id, messages.reply_to_message_id),
             is_unsent = MAX(messages.is_unsent, excluded.is_unsent),
             created_at = excluded.created_at,
             is_e2ee = excluded.is_e2ee",
        params![
            msg.id,
            msg.chat_mid,
            msg.sender_mid,
            msg.sender_name,
            i64::from(msg.is_outgoing),
            content_type,
            effective_text_body,
            effective_media_local_path,
            sticker_package_id,
            sticker_id,
            effective_extra_json,
            msg.reply_to_message_id,
            i64::from(msg.is_unsent),
            msg.created_at,
            i64::from(msg.is_e2ee),
        ],
    )?;

    if !effectively_unsent && !msg.reactions.is_empty() {
        for reaction in &msg.reactions {
            if !reaction.reactor_mid.trim().is_empty() {
                conn.execute(
                    "INSERT INTO message_reactions (message_id, reactor_mid, reaction_type, updated_at)
                     VALUES (?1, ?2, ?3, ?4)
                     ON CONFLICT(message_id, reactor_mid) DO UPDATE SET
                         reaction_type = excluded.reaction_type,
                         updated_at = excluded.updated_at",
                    params![
                        msg.id,
                        reaction.reactor_mid,
                        reaction.kind.as_str(),
                        msg.created_at,
                    ],
                )?;
            }
        }
    }

    conn.execute(
        "UPDATE chats
         SET last_message_preview = CASE
                 WHEN ?5 = 'unsupported' AND last_message_at = ?2 AND last_message_preview != ''
                 THEN last_message_preview
                 ELSE ?1
             END,
             last_message_at = ?2,
             is_e2ee_enabled = CASE WHEN ?3 != 0 THEN 1 ELSE is_e2ee_enabled END
         WHERE chat_mid = ?4 AND last_message_at <= ?2",
        params![
            effective_preview,
            msg.created_at,
            i64::from(msg.is_e2ee),
            msg.chat_mid,
            content_type,
        ],
    )?;

    Ok(())
}

fn existing_is_unsent(conn: &Connection, message_id: &str) -> bool {
    conn.query_row(
        "SELECT is_unsent FROM messages WHERE id = ?1",
        params![message_id],
        |row| row.get::<_, i64>(0),
    )
    .optional()
    .ok()
    .flatten()
    .is_some_and(|v| v != 0)
}

fn existing_file_meta(conn: &Connection, message_id: &str) -> Option<(String, u64)> {
    let (extra_raw, text_body): (Option<String>, String) = conn
        .query_row(
            "SELECT extra_json, text_body FROM messages WHERE id = ?1 AND content_type = 'file'",
            params![message_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .ok()
        .flatten()?;
    let extra_val = extra_raw
        .as_deref()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok());
    let file_name = extra_val
        .as_ref()
        .and_then(|v| v.get("file_name"))
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(text_body);
    let file_size = extra_val
        .as_ref()
        .and_then(|v| v.get("file_size"))
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    Some((file_name, file_size))
}

fn existing_video_preview_path(conn: &Connection, message_id: &str) -> Option<String> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT extra_json FROM messages WHERE id = ?1",
            params![message_id],
            |row| row.get(0),
        )
        .optional()
        .ok()
        .flatten()
        .flatten();
    raw.and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .and_then(|v| {
            v.get("preview_local_path")
                .and_then(serde_json::Value::as_str)
                .filter(|p| !p.is_empty())
                .map(str::to_string)
        })
}

fn map_message_row(row: &Row<'_>) -> rusqlite::Result<ChatMessage> {
    let id: String = row.get(0)?;
    let chat_mid: String = row.get(1)?;
    let sender_mid: String = row.get(2)?;
    let sender_name: Option<String> = row.get(3)?;
    let is_outgoing: i64 = row.get(4)?;
    let content_type: String = row.get(5)?;
    let text_body: String = row.get(6)?;
    let media_local_path: Option<String> = row.get(7)?;
    let sticker_package_id: Option<String> = row.get(8)?;
    let sticker_id: Option<String> = row.get(9)?;
    let created_at: i64 = row.get(10)?;
    let is_e2ee: i64 = row.get(11)?;
    let extra_json: Option<String> = row.get(12)?;
    let reply_to_message_id: Option<String> = row.get(13)?;
    let is_unsent: i64 = row.get(14)?;

    let extra_val = extra_json
        .as_deref()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok());

    let content = match content_type.as_str() {
        "text" => MessageContent::Text(text_body),
        "image" => MessageContent::Image {
            message_id: id.clone(),
            local_path: media_local_path.map(PathBuf::from),
        },
        "sticker" => MessageContent::Sticker {
            package_id: sticker_package_id.unwrap_or_default(),
            sticker_id: sticker_id.unwrap_or_default(),
            local_path: media_local_path.map(PathBuf::from),
        },
        "video" => {
            let duration_ms = extra_val
                .as_ref()
                .and_then(|v| v.get("duration_ms"))
                .and_then(serde_json::Value::as_u64);
            let preview_local_path = extra_val
                .as_ref()
                .and_then(|v| v.get("preview_local_path"))
                .and_then(serde_json::Value::as_str)
                .filter(|s| !s.is_empty())
                .map(PathBuf::from);
            MessageContent::Video {
                message_id: id.clone(),
                duration_ms,
                preview_local_path,
                local_path: media_local_path.map(PathBuf::from),
            }
        }
        "audio" => {
            let duration_ms = extra_val
                .as_ref()
                .and_then(|v| v.get("duration_ms"))
                .and_then(serde_json::Value::as_u64);
            MessageContent::Audio {
                message_id: id.clone(),
                duration_ms,
                local_path: media_local_path.map(PathBuf::from),
            }
        }
        "file" => {
            let file_name = extra_val
                .as_ref()
                .and_then(|v| v.get("file_name"))
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| text_body.clone());
            let file_size = extra_val
                .as_ref()
                .and_then(|v| v.get("file_size"))
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0);
            MessageContent::File {
                message_id: id.clone(),
                file_name,
                file_size,
                local_path: media_local_path.map(PathBuf::from),
            }
        }
        "location" => {
            let title = extra_val
                .as_ref()
                .and_then(|v| v.get("title"))
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
                .unwrap_or_default();
            let address = extra_val
                .as_ref()
                .and_then(|v| v.get("address"))
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
                .unwrap_or_default();
            let latitude = extra_val
                .as_ref()
                .and_then(|v| v.get("latitude"))
                .and_then(serde_json::Value::as_f64)
                .unwrap_or(0.0);
            let longitude = extra_val
                .as_ref()
                .and_then(|v| v.get("longitude"))
                .and_then(serde_json::Value::as_f64)
                .unwrap_or(0.0);
            MessageContent::Location {
                title,
                address,
                latitude,
                longitude,
            }
        }
        "flex" => {
            let alt_text = extra_val
                .as_ref()
                .and_then(|v| v.get("alt_text"))
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| text_body.clone());
            let flex_json = extra_val
                .as_ref()
                .and_then(|v| v.get("flex_json"))
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
                .unwrap_or_default();
            MessageContent::Flex {
                alt_text,
                flex_json,
            }
        }
        "call" => {
            let is_video = extra_val
                .as_ref()
                .and_then(|v| v.get("is_video"))
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
            let is_group = extra_val
                .as_ref()
                .and_then(|v| v.get("is_group"))
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
            let status = extra_val
                .as_ref()
                .and_then(|v| v.get("status"))
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| "NORMAL".to_string());
            let duration_ms = extra_val
                .as_ref()
                .and_then(|v| v.get("duration_ms"))
                .and_then(serde_json::Value::as_u64);
            MessageContent::Call {
                is_video,
                is_group,
                status,
                duration_ms,
            }
        }
        "contact" => {
            let mid = extra_val
                .as_ref()
                .and_then(|v| v.get("mid"))
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
                .unwrap_or_default();
            let display_name = extra_val
                .as_ref()
                .and_then(|v| v.get("display_name"))
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| text_body.clone());
            MessageContent::Contact { mid, display_name }
        }
        "chatevent" => MessageContent::ChatEvent { summary: text_body },
        _ => MessageContent::Unsupported(text_body),
    };

    Ok(ChatMessage {
        id,
        chat_mid,
        sender_mid,
        sender_name,
        is_outgoing: is_outgoing != 0,
        content,
        created_at,
        is_e2ee: is_e2ee != 0,
        reply_to_message_id,
        is_unsent: is_unsent != 0,
        reactions: Vec::new(),
    })
}

fn escape_like(input: &str) -> String {
    let mut escaped = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '\\' | '%' | '_' => {
                escaped.push('\\');
                escaped.push(ch);
            }
            _ => escaped.push(ch),
        }
    }
    escaped
}

fn build_snippet(text: &str, query: &str, max_chars: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= max_chars {
        return text.to_string();
    }

    let lower_text = text.to_lowercase();
    let lower_query = query.to_lowercase();
    let match_char_idx = lower_text
        .find(&lower_query)
        .map(|byte_idx| lower_text[..byte_idx].chars().count())
        .unwrap_or(0);

    let half = max_chars / 2;
    let start = match_char_idx.saturating_sub(half);
    let end = (start + max_chars).min(chars.len());
    let start = end.saturating_sub(max_chars);

    let mut snippet = String::new();
    if start > 0 {
        snippet.push('…');
    }
    for ch in &chars[start..end] {
        snippet.push(*ch);
    }
    if end < chars.len() {
        snippet.push('…');
    }
    snippet
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_chat(mid: &str, name: &str, last_at: i64) -> ChatSummary {
        ChatSummary {
            chat_mid: mid.to_string(),
            name: name.to_string(),
            chat_type: ChatType::User,
            avatar_url: None,
            avatar_local_path: None,
            last_message_preview: format!("Preview {mid}"),
            last_message_at: last_at,
            unread_count: 0,
            is_e2ee_enabled: true,
            is_muted: false,
            is_favorite: false,
        }
    }

    fn sample_text_msg(id: &str, chat_mid: &str, text: &str, created_at: i64) -> ChatMessage {
        ChatMessage {
            id: id.to_string(),
            chat_mid: chat_mid.to_string(),
            sender_mid: "u_sender".to_string(),
            sender_name: Some("Somchai".to_string()),
            is_outgoing: false,
            content: MessageContent::Text(text.to_string()),
            created_at,
            is_e2ee: true,
            reply_to_message_id: None,
            is_unsent: false,
            reactions: Vec::new(),
        }
    }

    #[test]
    fn chat_upsert_ordering_and_unread_counters() -> Result<()> {
        let mut store = SqliteStore::open_in_memory()?;
        store.upsert_chats(&[
            sample_chat("c1", "Alice", 100),
            sample_chat("c2", "สมชาย", 300),
            sample_chat("c3", "Team Group", 200),
        ])?;

        let chats = store.list_chats()?;
        assert_eq!(chats.len(), 3);
        assert_eq!(chats[0].chat_mid, "c2");
        assert_eq!(chats[1].chat_mid, "c3");
        assert_eq!(chats[2].chat_mid, "c1");

        store.increment_unread("c1")?;
        store.increment_unread("c1")?;
        let updated = store.list_chats()?;
        let c1 = updated
            .iter()
            .find(|c| c.chat_mid == "c1")
            .context("c1 should exist")?;
        assert_eq!(c1.unread_count, 2);

        store.mark_chat_read("c1")?;
        let after_read = store.list_chats()?;
        let c1 = after_read
            .iter()
            .find(|c| c.chat_mid == "c1")
            .context("c1 should exist")?;
        assert_eq!(c1.unread_count, 0);

        Ok(())
    }

    #[test]
    fn message_upsert_idempotency_and_chronological_pagination() -> Result<()> {
        let mut store = SqliteStore::open_in_memory()?;
        store.upsert_chat(&sample_chat("c1", "Alice", 500))?;

        let batch = vec![
            sample_text_msg("m1", "c1", "first", 100),
            sample_text_msg("m2", "c1", "second", 200),
            sample_text_msg("m3", "c1", "third", 300),
            sample_text_msg("m4", "c1", "fourth", 400),
            sample_text_msg("m5", "c1", "fifth", 500),
        ];
        store.upsert_messages(&batch)?;
        // Upsert duplicate with updated text to verify idempotency and FTS sync.
        store.upsert_message(&sample_text_msg("m3", "c1", "third updated", 300))?;

        // Latest 2 messages should be m4, m5 in chronological ASC order.
        let latest = store.list_messages_paged("c1", None, 2)?;
        assert_eq!(latest.len(), 2);
        assert_eq!(latest[0].id, "m4");
        assert_eq!(latest[1].id, "m5");

        // Load older messages before m4.created_at (400), limit 2 -> m2, m3 (ASC).
        let older = store.list_messages_paged("c1", Some(400), 2)?;
        assert_eq!(older.len(), 2);
        assert_eq!(older[0].id, "m2");
        assert_eq!(older[1].id, "m3");
        assert_eq!(
            older[1].content,
            MessageContent::Text("third updated".to_string())
        );

        // Load remaining oldest message before 200 -> m1.
        let oldest = store.list_messages_paged("c1", Some(200), 2)?;
        assert_eq!(oldest.len(), 1);
        assert_eq!(oldest[0].id, "m1");

        Ok(())
    }

    #[test]
    fn thai_and_english_search_including_substrings_and_short_queries() -> Result<()> {
        let mut store = SqliteStore::open_in_memory()?;
        store.upsert_chat(&sample_chat("c_thai", "ห้องคุยเล่น", 500))?;
        store.upsert_messages(&[
            sample_text_msg("m1", "c_thai", "ไปซื้อน้ำดื่มกันไหมตอนเย็น", 100),
            sample_text_msg("m2", "c_thai", "Hello from Ubuntu Rust Desktop!", 200),
            sample_text_msg("m3", "c_thai", "ดีครับ", 300),
        ])?;

        // Thai substring without spaces (FTS5 trigram path)
        let thai_hits = store.search_messages("น้ำดื่ม", 10)?;
        assert_eq!(thai_hits.len(), 1);
        assert_eq!(thai_hits[0].message_id, "m1");
        assert_eq!(thai_hits[0].chat_name, "ห้องคุยเล่น");

        // English case-insensitive substring (FTS5 trigram path)
        let en_hits = store.search_messages("ubuntu", 10)?;
        assert_eq!(en_hits.len(), 1);
        assert_eq!(en_hits[0].message_id, "m2");

        // Short (<3 chars) Thai query (LIKE fallback path)
        let short_thai = store.search_messages("ดี", 10)?;
        assert_eq!(short_thai.len(), 1);
        assert_eq!(short_thai[0].message_id, "m3");

        // Short (<3 chars) English query (LIKE fallback path)
        let short_en = store.search_messages("he", 10)?;
        assert_eq!(short_en.len(), 1);
        assert_eq!(short_en[0].message_id, "m2");

        Ok(())
    }

    #[test]
    fn update_media_local_path_persists_path() -> Result<()> {
        let mut store = SqliteStore::open_in_memory()?;
        store.upsert_chat(&sample_chat("c1", "Alice", 100))?;
        store.upsert_message(&ChatMessage {
            id: "img_1".to_string(),
            chat_mid: "c1".to_string(),
            sender_mid: "u1".to_string(),
            sender_name: Some("Alice".to_string()),
            is_outgoing: false,
            content: MessageContent::Image {
                message_id: "img_1".to_string(),
                local_path: None,
            },
            created_at: 100,
            is_e2ee: false,
            reply_to_message_id: None,
            is_unsent: false,
            reactions: Vec::new(),
        })?;

        let cached_path = PathBuf::from("/tmp/cache/images/img_1.jpg");
        store.update_media_local_path("img_1", &cached_path)?;

        let msgs = store.list_messages_paged("c1", None, 10)?;
        assert_eq!(msgs.len(), 1);
        assert_eq!(
            msgs[0].content,
            MessageContent::Image {
                message_id: "img_1".to_string(),
                local_path: Some(cached_path),
            }
        );

        Ok(())
    }

    #[test]
    fn contacts_meta_and_clear_all_work() -> Result<()> {
        let mut store = SqliteStore::open_in_memory()?;
        store.upsert_chat(&sample_chat("c1", "Alice", 100))?;
        store.upsert_message(&sample_text_msg("m1", "c1", "สวัสดีครับ", 100))?;
        store.upsert_contact("u1", "น้องมิ้นท์", Some("/avatar.jpg"))?;
        store.set_meta("last_sync_rev", "42")?;

        assert_eq!(store.get_contact_name("u1")?.as_deref(), Some("น้องมิ้นท์"));
        assert_eq!(store.get_meta("last_sync_rev")?.as_deref(), Some("42"));
        assert_eq!(store.search_messages("สวัสดี", 10)?.len(), 1);

        store.clear_all()?;

        assert!(store.list_chats()?.is_empty());
        assert!(store.list_messages_paged("c1", None, 10)?.is_empty());
        assert!(store.get_contact_name("u1")?.is_none());
        assert!(store.get_meta("last_sync_rev")?.is_none());
        assert!(store.search_messages("สวัสดี", 10)?.is_empty());

        Ok(())
    }

    #[test]
    fn message_upsert_updates_chat_preview_only_when_newer_and_avatar_path_persists() -> Result<()>
    {
        let mut store = SqliteStore::open_in_memory()?;
        let mut chat = sample_chat("c1", "น้องมิ้นท์", 200);
        chat.is_e2ee_enabled = false;
        store.upsert_chat(&chat)?;

        // Inserting an older message must NOT regress last_message_preview or last_message_at.
        store.upsert_message(&sample_text_msg("m_old", "c1", "ข้อความเก่า", 100))?;
        let chats = store.list_chats()?;
        assert_eq!(chats[0].last_message_preview, "Preview c1");
        assert_eq!(chats[0].last_message_at, 200);
        assert!(!chats[0].is_e2ee_enabled);

        // Inserting a newer E2EE message updates preview, timestamp, and enables E2EE flag.
        store.upsert_message(&sample_text_msg("m_new", "c1", "ข้อความใหม่ล่าสุด", 350))?;
        let chats = store.list_chats()?;
        assert_eq!(chats[0].last_message_preview, "ข้อความใหม่ล่าสุด");
        assert_eq!(chats[0].last_message_at, 350);
        assert!(chats[0].is_e2ee_enabled);

        // Updating avatar local path persists on chat summary.
        let avatar_path = PathBuf::from("/tmp/cache/avatars/c1.jpg");
        store.update_avatar_local_path("c1", &avatar_path)?;
        let chats = store.list_chats()?;
        assert_eq!(chats[0].avatar_local_path.as_deref(), Some(avatar_path.as_path()));

        Ok(())
    }

    #[test]
    fn upsert_chat_upgrades_uid_placeholder_and_never_downgrades_resolved_name() -> Result<()> {
        let mut store = SqliteStore::open_in_memory()?;

        // Start with UID placeholder name
        store.upsert_chat(&sample_chat("u12345", "u12345", 100))?;
        let chats = store.list_chats()?;
        assert_eq!(chats[0].name, "u12345");

        // Upgrade placeholder UID to resolved display name
        store.upsert_chat(&sample_chat("u12345", "สมชาย ใจดี", 200))?;
        let chats = store.list_chats()?;
        assert_eq!(chats[0].name, "สมชาย ใจดี");

        // Subsequent upsert with UID placeholder must NOT downgrade the resolved name
        store.upsert_chat(&sample_chat("u12345", "u12345", 300))?;
        let chats = store.list_chats()?;
        assert_eq!(chats[0].name, "สมชาย ใจดี");

        // Subsequent upsert with empty name must NOT downgrade the resolved name
        store.upsert_chat(&sample_chat("u12345", "", 400))?;
        let chats = store.list_chats()?;
        assert_eq!(chats[0].name, "สมชาย ใจดี");

        // Renaming to another valid display name DOES update the name
        store.upsert_chat(&sample_chat("u12345", "พี่สมชาย", 500))?;
        let chats = store.list_chats()?;
        assert_eq!(chats[0].name, "พี่สมชาย");

        // Message sender_name upgrades from None/empty and never downgrades
        let mut msg = sample_text_msg("m1", "u12345", "hello", 100);
        msg.sender_name = None;
        store.upsert_message(&msg)?;
        assert_eq!(store.list_messages_paged("u12345", None, 10)?[0].sender_name, None);

        msg.sender_name = Some("สมชาย".to_string());
        store.upsert_message(&msg)?;
        assert_eq!(
            store.list_messages_paged("u12345", None, 10)?[0]
                .sender_name
                .as_deref(),
            Some("สมชาย")
        );

        msg.sender_name = Some(String::new());
        store.upsert_message(&msg)?;
        assert_eq!(
            store.list_messages_paged("u12345", None, 10)?[0]
                .sender_name
                .as_deref(),
            Some("สมชาย")
        );

        Ok(())
    }

    #[test]
    fn rich_message_types_roundtrip_and_fts_search() -> Result<()> {
        let mut store = SqliteStore::open_in_memory()?;
        store.upsert_chat(&sample_chat("c_rich", "ห้องรวมสื่อ", 1_000))?;

        let flex_json = r#"{
            "type": "bubble",
            "body": {
                "type": "box",
                "layout": "vertical",
                "contents": [
                    { "type": "text", "text": "รายการโอนเงินสำเร็จ" },
                    { "type": "text", "text": "ยอดชำระค่าอินเทอร์เน็ต 899 บาท" }
                ]
            }
        }"#
        .to_string();

        let messages = vec![
            ChatMessage {
                id: "m_vid".to_string(),
                chat_mid: "c_rich".to_string(),
                sender_mid: "u1".to_string(),
                sender_name: Some("Alice".to_string()),
                is_outgoing: false,
                content: MessageContent::Video {
                    message_id: "m_vid".to_string(),
                    duration_ms: Some(45_000),
                    preview_local_path: None,
                    local_path: None,
                },
                created_at: 100,
                is_e2ee: true,
                reply_to_message_id: None,
                is_unsent: false,
                reactions: Vec::new(),
            },
            ChatMessage {
                id: "m_aud".to_string(),
                chat_mid: "c_rich".to_string(),
                sender_mid: "u1".to_string(),
                sender_name: Some("Alice".to_string()),
                is_outgoing: false,
                content: MessageContent::Audio {
                    message_id: "m_aud".to_string(),
                    duration_ms: Some(12_300),
                    local_path: Some(PathBuf::from("/tmp/cache/files/m_aud.m4a")),
                },
                created_at: 200,
                is_e2ee: true,
                reply_to_message_id: None,
                is_unsent: false,
                reactions: Vec::new(),
            },
            ChatMessage {
                id: "m_file".to_string(),
                chat_mid: "c_rich".to_string(),
                sender_mid: "u1".to_string(),
                sender_name: Some("Alice".to_string()),
                is_outgoing: false,
                content: MessageContent::File {
                    message_id: "m_file".to_string(),
                    file_name: "คู่มือใช้งาน_LINE_NUX.pdf".to_string(),
                    file_size: 1_536_000,
                    local_path: None,
                },
                created_at: 300,
                is_e2ee: false,
                reply_to_message_id: None,
                is_unsent: false,
                reactions: Vec::new(),
            },
            ChatMessage {
                id: "m_loc".to_string(),
                chat_mid: "c_rich".to_string(),
                sender_mid: "u1".to_string(),
                sender_name: Some("Alice".to_string()),
                is_outgoing: false,
                content: MessageContent::Location {
                    title: "สยามพารากอน".to_string(),
                    address: "991 ถนนพระรามที่ 1 ปทุมวัน กรุงเทพฯ".to_string(),
                    latitude: 13.7466,
                    longitude: 100.5347,
                },
                created_at: 400,
                is_e2ee: true,
                reply_to_message_id: None,
                is_unsent: false,
                reactions: Vec::new(),
            },
            ChatMessage {
                id: "m_flex".to_string(),
                chat_mid: "c_rich".to_string(),
                sender_mid: "u_bank".to_string(),
                sender_name: Some("Bank OA".to_string()),
                is_outgoing: false,
                content: MessageContent::Flex {
                    alt_text: "แจ้งเตือนโอนเงิน".to_string(),
                    flex_json: flex_json.clone(),
                },
                created_at: 500,
                is_e2ee: false,
                reply_to_message_id: None,
                is_unsent: false,
                reactions: Vec::new(),
            },
        ];

        store.upsert_messages(&messages)?;

        // Update video preview path and verify it persists even across server re-upsert without preview.
        let preview_path = PathBuf::from("/tmp/cache/images/vprev_m_vid.png");
        store.update_video_preview_path("m_vid", &preview_path)?;
        store.upsert_message(&messages[0])?;

        let loaded = store.list_messages_paged("c_rich", None, 10)?;
        assert_eq!(loaded.len(), 5);

        assert_eq!(
            loaded[0].content,
            MessageContent::Video {
                message_id: "m_vid".to_string(),
                duration_ms: Some(45_000),
                preview_local_path: Some(preview_path),
                local_path: None,
            }
        );
        assert_eq!(loaded[1].content, messages[1].content);
        assert_eq!(loaded[2].content, messages[2].content);
        assert_eq!(loaded[3].content, messages[3].content);
        assert_eq!(loaded[4].content, messages[4].content);

        // Verify FTS5 trigram search indexes Thai text inside Flex, Location, and File.
        let flex_hits = store.search_messages("อินเทอร์เน็ต", 10)?;
        assert_eq!(flex_hits.len(), 1);
        assert_eq!(flex_hits[0].message_id, "m_flex");

        let loc_hits = store.search_messages("สยามพารากอน", 10)?;
        assert_eq!(loc_hits.len(), 1);
        assert_eq!(loc_hits[0].message_id, "m_loc");

        let file_hits = store.search_messages("คู่มือใช้งาน", 10)?;
        assert_eq!(file_hits.len(), 1);
        assert_eq!(file_hits[0].message_id, "m_file");

        Ok(())
    }

    #[test]
    fn migrates_legacy_messages_table_without_extra_json() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let db_path = tmp.path().join("legacy.db");

        {
            let conn = Connection::open(&db_path)?;
            conn.execute_batch(
                "CREATE TABLE chats (
                    chat_mid TEXT PRIMARY KEY,
                    name TEXT NOT NULL,
                    chat_type TEXT NOT NULL DEFAULT 'user',
                    avatar_url TEXT,
                    avatar_local_path TEXT,
                    last_message_preview TEXT NOT NULL DEFAULT '',
                    last_message_at INTEGER NOT NULL DEFAULT 0,
                    unread_count INTEGER NOT NULL DEFAULT 0,
                    is_e2ee_enabled INTEGER NOT NULL DEFAULT 0
                );
                CREATE TABLE messages (
                    id TEXT PRIMARY KEY,
                    chat_mid TEXT NOT NULL,
                    sender_mid TEXT NOT NULL,
                    sender_name TEXT,
                    is_outgoing INTEGER NOT NULL DEFAULT 0,
                    content_type TEXT NOT NULL,
                    text_body TEXT NOT NULL DEFAULT '',
                    media_local_path TEXT,
                    sticker_package_id TEXT,
                    sticker_id TEXT,
                    created_at INTEGER NOT NULL,
                    is_e2ee INTEGER NOT NULL DEFAULT 0
                );
                INSERT INTO chats (chat_mid, name, last_message_at) VALUES ('c1', 'Legacy Chat', 100);
                INSERT INTO messages (id, chat_mid, sender_mid, content_type, text_body, created_at)
                VALUES ('m_old', 'c1', 'u1', 'text', 'ข้อความเก่าก่อนอัปเกรด', 100);",
            )?;
        }

        // Opening via SqliteStore::open must run init_schema() and add `extra_json` safely.
        let mut store = SqliteStore::open(&db_path)?;
        let existing = store.list_messages_paged("c1", None, 10)?;
        assert_eq!(existing.len(), 1);
        assert_eq!(
            existing[0].content,
            MessageContent::Text("ข้อความเก่าก่อนอัปเกรด".to_string())
        );

        // And storing a rich message using `extra_json` must succeed.
        store.upsert_message(&ChatMessage {
            id: "m_loc_new".to_string(),
            chat_mid: "c1".to_string(),
            sender_mid: "u1".to_string(),
            sender_name: Some("Alice".to_string()),
            is_outgoing: false,
            content: MessageContent::Location {
                title: "Chiang Mai".to_string(),
                address: "Thailand".to_string(),
                latitude: 18.7883,
                longitude: 98.9853,
            },
            created_at: 200,
            is_e2ee: false,
            reply_to_message_id: None,
            is_unsent: false,
            reactions: Vec::new(),
        })?;

        let all = store.list_messages_paged("c1", None, 10)?;
        assert_eq!(all.len(), 2);
        assert!(matches!(all[1].content, MessageContent::Location { .. }));

        Ok(())
    }

    #[test]
    fn call_contact_and_chatevent_roundtrip_and_fts_search() -> Result<()> {
        let mut store = SqliteStore::open_in_memory()?;
        store.upsert_chat(&sample_chat("c_events", "ห้องทดสอบระบบ", 1_000))?;

        let messages = vec![
            ChatMessage {
                id: "m_call_audio".to_string(),
                chat_mid: "c_events".to_string(),
                sender_mid: "u_alice".to_string(),
                sender_name: Some("Alice".to_string()),
                is_outgoing: false,
                content: MessageContent::Call {
                    is_video: false,
                    is_group: false,
                    status: "NORMAL".to_string(),
                    duration_ms: Some(65_000),
                },
                created_at: 100,
                is_e2ee: true,
                reply_to_message_id: None,
                is_unsent: false,
                reactions: Vec::new(),
            },
            ChatMessage {
                id: "m_call_missed".to_string(),
                chat_mid: "c_events".to_string(),
                sender_mid: "u_alice".to_string(),
                sender_name: Some("Alice".to_string()),
                is_outgoing: false,
                content: MessageContent::Call {
                    is_video: true,
                    is_group: false,
                    status: "NO_ANSWER".to_string(),
                    duration_ms: None,
                },
                created_at: 200,
                is_e2ee: true,
                reply_to_message_id: None,
                is_unsent: false,
                reactions: Vec::new(),
            },
            ChatMessage {
                id: "m_contact".to_string(),
                chat_mid: "c_events".to_string(),
                sender_mid: "u_alice".to_string(),
                sender_name: Some("Alice".to_string()),
                is_outgoing: false,
                content: MessageContent::Contact {
                    mid: "u_somchai_dev".to_string(),
                    display_name: "สมชาย วิศวกร".to_string(),
                },
                created_at: 300,
                is_e2ee: true,
                reply_to_message_id: None,
                is_unsent: false,
                reactions: Vec::new(),
            },
            ChatMessage {
                id: "m_chatevent".to_string(),
                chat_mid: "c_events".to_string(),
                sender_mid: "u_alice".to_string(),
                sender_name: Some("Alice".to_string()),
                is_outgoing: false,
                content: MessageContent::ChatEvent {
                    summary: "สมชาย เปลี่ยนชื่อกลุ่มเป็น \"ทีมพัฒนา Rust\"".to_string(),
                },
                created_at: 400,
                is_e2ee: false,
                reply_to_message_id: None,
                is_unsent: false,
                reactions: Vec::new(),
            },
        ];

        store.upsert_messages(&messages)?;

        let loaded = store.list_messages_paged("c_events", None, 10)?;
        assert_eq!(loaded.len(), 4);
        assert_eq!(loaded[0].content, messages[0].content);
        assert_eq!(loaded[1].content, messages[1].content);
        assert_eq!(loaded[2].content, messages[2].content);
        assert_eq!(loaded[3].content, messages[3].content);

        // Verify FTS5 trigram search indexes Contact display_name and ChatEvent summary.
        let contact_hits = store.search_messages("วิศวกร", 10)?;
        assert_eq!(contact_hits.len(), 1);
        assert_eq!(contact_hits[0].message_id, "m_contact");

        let event_hits = store.search_messages("ทีมพัฒนา", 10)?;
        assert_eq!(event_hits.len(), 1);
        assert_eq!(event_hits[0].message_id, "m_chatevent");

        Ok(())
    }

    #[test]
    fn upsert_message_never_overwrites_real_message_with_undecrypted_unsupported_echo() -> Result<()> {
        let mut store = SqliteStore::open_in_memory()?;
        store.upsert_chat(&sample_chat("c_e2ee", "น้องมิ้นท์", 100))?;

        let real_text = ChatMessage {
            id: "msg_e2ee_1".to_string(),
            chat_mid: "c_e2ee".to_string(),
            sender_mid: "u_me".to_string(),
            sender_name: Some("Me".to_string()),
            is_outgoing: true,
            content: MessageContent::Text("ข้อความลับที่ส่งออกไปแล้ว".to_string()),
            created_at: 500,
            is_e2ee: true,
            reply_to_message_id: None,
            is_unsent: false,
            reactions: Vec::new(),
        };
        store.upsert_message(&real_text)?;

        // Simulate an undecrypted SEND_MESSAGE echo arriving with the same message ID.
        let undecrypted_echo = ChatMessage {
            id: "msg_e2ee_1".to_string(),
            chat_mid: "c_e2ee".to_string(),
            sender_mid: "u_me".to_string(),
            sender_name: None,
            is_outgoing: true,
            content: MessageContent::Unsupported("Encrypted message".to_string()),
            created_at: 500,
            is_e2ee: true,
            reply_to_message_id: None,
            is_unsent: false,
            reactions: Vec::new(),
        };
        store.upsert_message(&undecrypted_echo)?;

        let loaded = store
            .get_message_by_id("msg_e2ee_1")?
            .context("msg_e2ee_1 should exist")?;
        assert_eq!(
            loaded.content,
            MessageContent::Text("ข้อความลับที่ส่งออกไปแล้ว".to_string())
        );

        let chats = store.list_chats()?;
        assert_eq!(chats[0].last_message_preview, "ข้อความลับที่ส่งออกไปแล้ว");

        // Also verify rich message (File with extra_json) is protected against an unsupported echo.
        let real_file = ChatMessage {
            id: "msg_file_1".to_string(),
            chat_mid: "c_e2ee".to_string(),
            sender_mid: "u_me".to_string(),
            sender_name: Some("Me".to_string()),
            is_outgoing: true,
            content: MessageContent::File {
                message_id: "msg_file_1".to_string(),
                file_name: "spec.pdf".to_string(),
                file_size: 4096,
                local_path: Some(PathBuf::from("/tmp/spec.pdf")),
            },
            created_at: 600,
            is_e2ee: true,
            reply_to_message_id: None,
            is_unsent: false,
            reactions: Vec::new(),
        };
        store.upsert_message(&real_file)?;

        let file_echo = ChatMessage {
            id: "msg_file_1".to_string(),
            chat_mid: "c_e2ee".to_string(),
            sender_mid: "u_me".to_string(),
            sender_name: None,
            is_outgoing: true,
            content: MessageContent::Unsupported("Encrypted message".to_string()),
            created_at: 600,
            is_e2ee: true,
            reply_to_message_id: None,
            is_unsent: false,
            reactions: Vec::new(),
        };
        store.upsert_message(&file_echo)?;

        let loaded_file = store
            .get_message_by_id("msg_file_1")?
            .context("msg_file_1 should exist")?;
        assert_eq!(loaded_file.content, real_file.content);

        // Conversely, upgrading an existing `unsupported` message to a real decrypted message MUST work.
        let initial_unsupported = ChatMessage {
            id: "msg_upgrade_1".to_string(),
            chat_mid: "c_e2ee".to_string(),
            sender_mid: "u_other".to_string(),
            sender_name: None,
            is_outgoing: false,
            content: MessageContent::Unsupported("Encrypted message".to_string()),
            created_at: 700,
            is_e2ee: true,
            reply_to_message_id: None,
            is_unsent: false,
            reactions: Vec::new(),
        };
        store.upsert_message(&initial_unsupported)?;

        let decrypted = ChatMessage {
            content: MessageContent::Text("ถอดรหัสสำเร็จแล้ว".to_string()),
            ..initial_unsupported
        };
        store.upsert_message(&decrypted)?;
        let loaded_upgraded = store
            .get_message_by_id("msg_upgrade_1")?
            .context("msg_upgrade_1 should exist")?;
        assert_eq!(
            loaded_upgraded.content,
            MessageContent::Text("ถอดรหัสสำเร็จแล้ว".to_string())
        );

        Ok(())
    }

    #[test]
    fn read_receipts_upsert_overwrite_cascade_and_clear_work() -> Result<()> {
        let mut store = SqliteStore::open_in_memory()?;
        store.upsert_chat(&ChatSummary {
            chat_mid: "c_group".to_string(),
            name: "Rust Group".to_string(),
            chat_type: ChatType::Group,
            avatar_url: None,
            avatar_local_path: None,
            last_message_preview: String::new(),
            last_message_at: 100,
            unread_count: 0,
            is_e2ee_enabled: false,
            is_muted: false,
            is_favorite: false,
        })?;
        store.upsert_chat(&ChatSummary {
            chat_mid: "u_other".to_string(),
            name: "Other".to_string(),
            chat_type: ChatType::User,
            avatar_url: None,
            avatar_local_path: None,
            last_message_preview: String::new(),
            last_message_at: 100,
            unread_count: 0,
            is_e2ee_enabled: true,
            is_muted: false,
            is_favorite: false,
        })?;

        let r1 = ReadReceipt {
            chat_mid: "c_group".to_string(),
            reader_mid: "u_alice".to_string(),
            last_read_message_id: "100".to_string(),
            read_at: 1000,
        };
        let r2 = ReadReceipt {
            chat_mid: "c_group".to_string(),
            reader_mid: "u_bob".to_string(),
            last_read_message_id: "120".to_string(),
            read_at: 1200,
        };
        store.upsert_read_receipts(&[r1, r2])?;
        assert_eq!(store.list_read_receipts("c_group")?.len(), 2);

        // Overwrite existing (chat_mid, reader_mid)
        let r1_updated = ReadReceipt {
            chat_mid: "c_group".to_string(),
            reader_mid: "u_alice".to_string(),
            last_read_message_id: "250".to_string(),
            read_at: 2500,
        };
        store.upsert_read_receipt(&r1_updated)?;
        let listed = store.list_read_receipts("c_group")?;
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0], r1_updated);
        assert_eq!(listed[1].reader_mid, "u_bob");

        // Foreign key ON DELETE CASCADE when parent chat is removed
        store.upsert_read_receipt(&ReadReceipt {
            chat_mid: "u_other".to_string(),
            reader_mid: "u_other".to_string(),
            last_read_message_id: "50".to_string(),
            read_at: 500,
        })?;
        assert_eq!(store.list_read_receipts("u_other")?.len(), 1);
        store
            .conn
            .execute("DELETE FROM chats WHERE chat_mid = ?1", params!["u_other"])?;
        assert!(store.list_read_receipts("u_other")?.is_empty());

        // clear_all wipes remaining read_receipts
        store.clear_all()?;
        assert!(store.list_read_receipts("c_group")?.is_empty());

        Ok(())
    }

    #[test]
    fn reply_reactions_and_unsend_persist_and_scrub_fts_index() -> Result<()> {
        let mut store = SqliteStore::open_in_memory()?;
        store.upsert_chat(&sample_chat("c1", "น้องมิ้นท์", 100))?;

        let orig = sample_text_msg("m1", "c1", "ไปกินชาเขียวกันไหม", 100);
        let mut reply = sample_text_msg("m2", "c1", "ความลับสุดยอดที่จะยกเลิก", 200);
        reply.is_outgoing = true;
        reply.reply_to_message_id = Some("m1".to_string());

        store.upsert_message(&orig)?;
        store.upsert_message(&reply)?;

        // Reply target persists and is preserved across a later upsert without reply_to_message_id.
        let mut reply_resync = reply.clone();
        reply_resync.reply_to_message_id = None;
        store.upsert_message(&reply_resync)?;
        let loaded_reply = store
            .get_message_by_id("m2")?
            .context("m2 should exist")?;
        assert_eq!(loaded_reply.reply_to_message_id.as_deref(), Some("m1"));
        assert!(!loaded_reply.is_unsent);

        // Reactions upsert, overwrite, hydrate in list_messages_paged, and remove cleanly.
        store.upsert_message_reaction("m1", "u_alice", ReactionKind::Nice, 300)?;
        store.upsert_message_reaction("m1", "u_bob", ReactionKind::Love, 310)?;
        store.upsert_message_reaction("m1", "u_alice", ReactionKind::Fun, 320)?;
        let m1_loaded = store
            .get_message_by_id("m1")?
            .context("m1 should exist")?;
        assert_eq!(
            m1_loaded.reactions,
            vec![
                MessageReaction {
                    reactor_mid: "u_bob".to_string(),
                    kind: ReactionKind::Love,
                },
                MessageReaction {
                    reactor_mid: "u_alice".to_string(),
                    kind: ReactionKind::Fun,
                },
            ]
        );
        store.remove_message_reaction("m1", "u_bob")?;
        assert_eq!(store.list_message_reactions("m1")?.len(), 1);

        // Verify FTS finds m2 before unsend.
        assert_eq!(store.search_messages("ความลับสุดยอด", 10)?.len(), 1);

        // Attach a reaction to m2, then unsend m2.
        store.upsert_message_reaction("m2", "u_alice", ReactionKind::Nice, 350)?;
        let chat_mid = store.mark_message_unsent("m2")?;
        assert_eq!(chat_mid.as_deref(), Some("c1"));

        // Unsent message must have is_unsent = true, cleared reactions, empty FTS hit, and updated chat preview.
        let after_unsend = store
            .get_message_by_id("m2")?
            .context("m2 should remain as unsent tombstone")?;
        assert!(after_unsend.is_unsent);
        assert!(after_unsend.reactions.is_empty());
        assert!(store.search_messages("ความลับสุดยอด", 10)?.is_empty());

        let chats = store.list_chats()?;
        assert_eq!(chats[0].last_message_preview, "ยกเลิกข้อความแล้ว");

        // A stale server sync must NEVER resurrect an unsent message.
        store.upsert_message(&reply)?;
        let still_unsent = store
            .get_message_by_id("m2")?
            .context("m2 should stay unsent")?;
        assert!(still_unsent.is_unsent);
        assert!(store.search_messages("ความลับสุดยอด", 10)?.is_empty());

        // clear_all wipes reactions too.
        store.clear_all()?;
        assert!(store.list_message_reactions("m1")?.is_empty());

        Ok(())
    }

    #[test]
    fn favorite_sorts_to_top_and_muted_persists_with_legacy_migration() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let db_path = tmp.path().join("legacy_chats.db");

        {
            let conn = Connection::open(&db_path)?;
            conn.execute_batch(
                "CREATE TABLE chats (
                    chat_mid TEXT PRIMARY KEY,
                    name TEXT NOT NULL,
                    chat_type TEXT NOT NULL DEFAULT 'user',
                    avatar_url TEXT,
                    avatar_local_path TEXT,
                    last_message_preview TEXT NOT NULL DEFAULT '',
                    last_message_at INTEGER NOT NULL DEFAULT 0,
                    unread_count INTEGER NOT NULL DEFAULT 0,
                    is_e2ee_enabled INTEGER NOT NULL DEFAULT 0
                );
                INSERT INTO chats (chat_mid, name, last_message_at) VALUES ('c_old', 'Old Chat', 100);
                INSERT INTO chats (chat_mid, name, last_message_at) VALUES ('c_new', 'New Chat', 500);",
            )?;
        }

        let store = SqliteStore::open(&db_path)?;
        let initial = store.list_chats()?;
        assert_eq!(initial[0].chat_mid, "c_new");
        assert_eq!(initial[1].chat_mid, "c_old");
        assert!(!initial[0].is_favorite);
        assert!(!initial[0].is_muted);

        // Favorite c_old -> sorts ahead of c_new despite older timestamp
        store.set_chat_favorite("c_old", true)?;
        store.set_chat_muted("c_new", true)?;

        let ordered = store.list_chats()?;
        assert_eq!(ordered[0].chat_mid, "c_old");
        assert!(ordered[0].is_favorite);
        assert!(!ordered[0].is_muted);
        assert_eq!(ordered[1].chat_mid, "c_new");
        assert!(!ordered[1].is_favorite);
        assert!(ordered[1].is_muted);

        let single = store.get_chat("c_new")?.context("c_new should exist")?;
        assert!(single.is_muted);

        Ok(())
    }

    #[test]
    fn drafts_and_interrupted_text_survive_restart_without_automatic_retry() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let db = tmp.path().join("draft.db");
        let mut s = SqliteStore::open(&db)?;
        s.save_draft("me", "a", "ร่าง")?;
        s.save_draft("me", "b", " ข้อความ\n 2 ")?;
        s.save_draft("other", "b", "private")?;
        let item = s.enqueue_text("me", "a", "ร่าง", Some("original"))?;
        drop(s);
        let mut s = SqliteStore::open(&db)?;
        assert_eq!(s.drafts("me")?, vec![("b".into(), " ข้อความ\n 2 ".into())]);
        assert!(s.recover_outbox("other")?.is_empty());
        let recovered = s.recover_outbox("me")?;
        assert_eq!(recovered.len(), 1);
        assert!(!recovered[0].sending);
        assert!(s.claim_retry("other", item.id)?.is_none());
        assert_eq!(s.claim_retry("me", item.id)?, Some(item.clone()));
        assert!(s.claim_retry("me", item.id)?.is_none());
        assert!(!s.remove_text("me", item.id, false)?);
        s.release_text("me", item.id)?;
        assert!(s.remove_text("me", item.id, false)?);
        s.save_draft("me", "b", "")?;
        assert!(s.drafts("me")?.is_empty());
        s.enqueue_text("me", "c", "pending", None)?;
        s.clear_all()?;
        assert!(s.drafts("other")?.is_empty());
        assert!(s.recover_outbox("me")?.is_empty());
        Ok(())
    }

    #[test]
    fn search_context_reaches_beyond_latest_page_and_breaks_timestamp_ties() -> Result<()> {
        let mut s = SqliteStore::open_in_memory()?;
        let messages: Vec<_> = (0..120)
            .map(|i| {
                sample_text_msg(
                    &format!("m{i:03}"),
                    "a",
                    if i == 25 { "ค้นหา" } else { "hello" },
                    100,
                )
            })
            .collect();
        s.upsert_messages(&messages)?;
        let hit = s.search_messages("ค้นหา", 1)?.remove(0);
        assert!(!s
            .list_messages_paged("a", None, 50)?
            .iter()
            .any(|m| m.id == hit.message_id));
        let context = s.message_context("a", &hit.message_id)?;
        assert_eq!(context.len(), 41);
        assert_eq!(context[20].id, "m025");
        assert_eq!(context[0].id, "m005");
        assert!(s.message_context("b", &hit.message_id)?.is_empty());
        s.mark_message_unsent(&hit.message_id)?;
        assert!(s.message_context("a", &hit.message_id)?.is_empty());
        Ok(())
    }

    #[test]
    fn saved_messages_are_references_and_respect_unsend() -> Result<()> {
        let mut store = SqliteStore::open_in_memory()?;
        store.upsert_message(&sample_text_msg("id", "chat", "สวัสดี", 100))?;
        for _ in 0..2 {
            store.set_saved_message("me", "id", true)?;
        }
        assert_eq!(store.saved_messages("me")?.len(), 1);
        assert_eq!(store.saved_messages("me")?[0].snippet, "สวัสดี");
        assert!(store.saved_messages("other")?.is_empty());
        store.set_saved_message("me", "id", false)?;
        assert!(store.saved_messages("me")?.is_empty());
        assert!(store.get_message_by_id("id")?.is_some());
        store.set_saved_message("me", "id", true)?;
        store.mark_message_unsent("id")?;
        assert!(store.saved_messages("me")?.is_empty());
        assert!(store.set_saved_message("me", "id", true).is_err());
        store.clear_all()?;
        Ok(())
    }

    #[test]
    fn chat_tools_survive_restart_and_clear_on_logout() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("tools.db");
        let mut data = crate::domain::ChatTools::default();
        data.folders
            .entry("ลูกค้า".into())
            .or_default()
            .insert("a".into());
        data.folders
            .entry("งาน".into())
            .or_default()
            .insert("a".into());
        data.replies.insert("ตอบ".into(), "รับทราบครับ".into());
        SqliteStore::open(&path)?.save_chat_tools("me", &data)?;
        let mut store = SqliteStore::open(&path)?;
        assert_eq!(store.chat_tools("me")?, data);
        assert_eq!(store.chat_tools("other")?, Default::default());
        store.clear_all()?;
        assert_eq!(store.chat_tools("me")?, Default::default());
        Ok(())
    }

    #[test]
    fn management_filter_combines_sender_date_type_and_keyset() -> Result<()> {
        use crate::domain::{MessageFilter, PAGE};
        let mut store = SqliteStore::open_in_memory()?;
        let messages: Vec<_> = (0..60)
            .map(|i| sample_text_msg(&format!("id{i:02}"), "a", "ราคา 100%", 10))
            .collect();
        store.upsert_messages(&messages)?;
        store.upsert_message(&sample_text_msg("other", "b", "ราคา", 10))?;
        store.upsert_message(&sample_text_msg("later", "a", "ราคา", 11))?;
        store.mark_message_unsent("id00")?;
        let mut f = MessageFilter {
            query: "ราคา".into(),
            room: Some("a".into()),
            sender: "som".into(),
            kind: "text".into(),
            from: Some(10),
            until: Some(11),
            ..Default::default()
        };
        let first = store.browse_messages(&f)?;
        assert_eq!(first.len(), PAGE + 1);
        assert_eq!(first[0].id, "id59");
        f.before = Some((10, first[PAGE - 1].id.clone()));
        let next = store.browse_messages(&f)?;
        assert_eq!(next.len(), 59 - PAGE);
        assert_eq!(next[0].id, first[PAGE].id);
        f.before = None;
        f.sender = "missing".into();
        assert!(store.browse_messages(&f)?.is_empty());
        f.sender.clear();
        f.query = "%".into();
        f.room = None;
        f.until = None;
        assert!(store
            .browse_messages(&f)?
            .iter()
            .all(|m| m.chat_mid == "a" && m.created_at == 10));
        f.gallery = true;
        f.kind.clear();
        f.query.clear();
        assert!(store.browse_messages(&f)?.is_empty());
        let mut file = sample_text_msg("bill", "a", "", 10);
        file.content = MessageContent::File {
            message_id: "bill".into(),
            file_name: "ใบเสร็จ.pdf".into(),
            file_size: 123,
            local_path: None,
        };
        store.upsert_message(&file)?;
        f.query = "ใบเสร็จ".into();
        assert_eq!(store.browse_messages(&f)?[0].id, "bill");
        Ok(())
    }

    #[test]
    fn export_escapes_markup_omits_unsent_and_never_overwrites() -> Result<()> {
        use crate::domain::ExportFormat;
        let tmp = tempfile::tempdir()?;
        let db = tmp.path().join("db");
        let mut store = SqliteStore::open(&db)?;
        store.upsert_chat(&sample_chat("a", "<ลูกค้า>", 10))?;
        store.upsert_message(&sample_text_msg("2", "a", "<script>alert(1)</script>", 12))?;
        store.upsert_message(&sample_text_msg("1", "a", "สวัสดี", 11))?;
        store.upsert_message(&sample_text_msg("3", "a", "secret", 13))?;
        store.mark_message_unsent("3")?;
        store.upsert_message(&sample_text_msg("4", "b", "other-room", 14))?;
        let reader = SqliteStore::open_read_only(&db)?;
        for fmt in [ExportFormat::Text, ExportFormat::Json, ExportFormat::Html] {
            let file = tmp.path().join(fmt.extension());
            assert_eq!(reader.export_chat("a", fmt, &file)?, 2);
            let text = std::fs::read_to_string(&file)?;
            assert!(!text.contains("secret") && !text.contains("other-room"));
            assert!(text.find("สวัสดี").unwrap() < text.find("alert").unwrap());
            if fmt == ExportFormat::Html {
                assert!(!text.contains("<script>") && text.contains("&lt;script&gt;"));
            }
            if fmt == ExportFormat::Json {
                let data: serde_json::Value = serde_json::from_str(&text)?;
                assert_eq!(data["messages"][0]["text"], "สวัสดี");
            }
            assert!(reader.export_chat("a", fmt, &file).is_err());
            assert_eq!(text, std::fs::read_to_string(file)?);
        }
        Ok(())
    }

    #[test]
    fn automation_restarts_ordered_preserving_drafts_and_uncertain_sends() -> Result<()> {
        use crate::domain::automation::*;
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("automation.db");
        let mut s = SqliteStore::open(&path)?;
        s.upsert_chat(&sample_chat("a", "A", 1))?;
        let schedule = |due| Change::Schedule {
            chat_mid: "a".into(),
            body: "later".into(),
            due,
        };
        assert!(s.change_automation("me", schedule(1), 1).is_err());
        s.change_automation("me", schedule(30), 1)?;
        s.queue_offline("me", "a", "first", Some("original"), 10)?;
        s.save_draft("me", "a", "new")?;
        assert!(s.automation("other")?.jobs.is_empty());
        assert!(s.take_due("me", 40, false, true)?.is_none());
        drop(s);
        let mut s = SqliteStore::open(&path)?;
        let first = s.take_due("me", 20, true, true)?.unwrap().pending.unwrap();
        assert_eq!(first.reply_to_message_id.as_deref(), Some("original"));
        assert!(s.take_due("me", 40, true, true)?.is_none());
        s.remove_text("me", first.id, true)?;
        assert!(s.take_due("me", 29, true, true)?.is_none());
        let item = s.take_due("me", 30, true, true)?.unwrap().pending.unwrap();
        assert_eq!(item.text, "later");
        assert_eq!(s.drafts("me")?[0].1, "new");
        drop(s);
        let mut s = SqliteStore::open(&path)?;
        assert!(!s.recover_outbox("me")?[0].sending);
        assert!(s.take_due("me", 50, true, true)?.is_none());
        s.change_automation("me", schedule(80), 50)?;
        let id = s.automation("me")?.jobs[0].id;
        assert!(s
            .change_automation("other", Change::Remove(id), 60)
            .is_err());
        s.change_automation("me", Change::Remove(id), 60)?;
        assert!(s.take_due("me", 100, true, true)?.is_none());
        Ok(())
    }

    #[test]
    fn automation_reminder_fires_once_offline_and_unsend_removes_it() -> Result<()> {
        use crate::domain::automation::*;
        let mut s = SqliteStore::open_in_memory()?;
        s.upsert_chat(&sample_chat("a", "A", 1))?;
        s.upsert_message(&sample_text_msg("id", "a", "hello", 1))?;
        let change = Change::Remind {
            chat_mid: "a".into(),
            message_id: "id".into(),
            due: 10,
        };
        s.change_automation("me", change.clone(), 2)?;
        // When deliver_reminders is false (quiet/concealed), reminder stays pending and unfired.
        assert!(s.take_due("me", 10, false, false)?.is_none());
        assert!(!s.automation("me")?.jobs[0].fired);
        // Once deliver_reminders is true, it fires once.
        assert_eq!(s.take_due("me", 10, false, true)?.unwrap().reminders, vec!["a"]);
        assert!(s.take_due("me", 11, true, true)?.is_none());
        assert!(s.automation("me")?.jobs[0].fired);
        s.mark_message_unsent("id")?;
        assert!(s.automation("me")?.jobs.is_empty());
        assert!(s.change_automation("me", change, 2).is_err());
        Ok(())
    }

    #[test]
    fn automation_reply_filters_and_cooldown_survive_restart() -> Result<()> {
        use crate::domain::automation::*;
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("reply.db");
        let mut s = SqliteStore::open(&path)?;
        let mut group = sample_chat("group", "G", 1);
        group.chat_type = ChatType::Group;
        s.upsert_chat(&group)?;
        s.upsert_chat(&sample_chat("u_sender", "A", 1))?;
        let rule = |mid: &str| Change::Reply {
            chat_mid: mid.into(),
            rule: Some(ReplyRule {
                keyword: "Hello".into(),
                text: "away".into(),
            }),
        };
        assert!(s.change_automation("me", rule("group"), 1).is_err());
        s.change_automation("me", rule("u_sender"), 1)?;
        let prefs = s.preferences("me")?;
        let mut msg = sample_text_msg("id", "u_sender", "HELLO!", 3);
        assert!(s.auto_reply("me", &prefs, &msg, 500_000)?.is_none());
        msg.is_outgoing = true;
        assert!(s.auto_reply("me", &prefs, &msg, 3)?.is_none());
        msg.is_outgoing = false;
        assert_eq!(s.auto_reply("me", &prefs, &msg, 3)?.unwrap().text, "away");
        drop(s);
        let mut s = SqliteStore::open(&path)?;
        msg.created_at = 1_800_002;
        msg.id = "next".into();
        assert!(s.auto_reply("me", &prefs, &msg, 1_800_002)?.is_none());
        assert!(s.auto_reply("me", &prefs, &msg, 1_800_003)?.is_some());
        s.queue_offline("me", "u_sender", "test", None, 10)?;
        s.clear_all()?;
        assert!(s.automation("me")?.jobs.is_empty());
        assert!(s.preferences("me")?.rules.is_empty());
        Ok(())
    }

    #[test]
    fn clear_all_media_paths_preserves_extra_metadata() -> Result<()> {
        let mut s = SqliteStore::open_in_memory()?;
        let mut chat = sample_chat("c1", "Alice", 10);
        chat.avatar_local_path = Some(PathBuf::from("/cache/avatars/c1.jpg"));
        s.upsert_chat(&chat)?;

        let file_msg = ChatMessage {
            id: "f1".into(),
            chat_mid: "c1".into(),
            sender_mid: "c1".into(),
            sender_name: None,
            is_outgoing: false,
            content: MessageContent::File {
                message_id: "f1".into(),
                file_name: "report.pdf".into(),
                file_size: 4096,
                local_path: Some(PathBuf::from("/cache/files/f1_report.pdf")),
            },
            created_at: 100,
            is_e2ee: true,
            reply_to_message_id: None,
            is_unsent: false,
            reactions: vec![],
        };
        let video_msg = ChatMessage {
            id: "v1".into(),
            chat_mid: "c1".into(),
            sender_mid: "c1".into(),
            sender_name: None,
            is_outgoing: false,
            content: MessageContent::Video {
                message_id: "v1".into(),
                duration_ms: Some(15_000),
                preview_local_path: Some(PathBuf::from("/cache/images/vprev_v1.jpg")),
                local_path: Some(PathBuf::from("/cache/files/v1.mp4")),
            },
            created_at: 200,
            is_e2ee: false,
            reply_to_message_id: None,
            is_unsent: false,
            reactions: vec![],
        };
        let img_msg = ChatMessage {
            id: "i1".into(),
            chat_mid: "c1".into(),
            sender_mid: "c1".into(),
            sender_name: None,
            is_outgoing: false,
            content: MessageContent::Image {
                message_id: "i1".into(),
                local_path: Some(PathBuf::from("/cache/images/i1.png")),
            },
            created_at: 300,
            is_e2ee: false,
            reply_to_message_id: None,
            is_unsent: false,
            reactions: vec![],
        };
        s.upsert_messages(&[file_msg, video_msg, img_msg])?;

        s.clear_all_media_paths()?;

        let loaded_chat = s.get_chat("c1")?.unwrap();
        assert_eq!(loaded_chat.avatar_local_path, None);

        match s.get_message_by_id("f1")?.unwrap().content {
            MessageContent::File {
                file_name,
                file_size,
                local_path,
                ..
            } => {
                assert_eq!(file_name, "report.pdf");
                assert_eq!(file_size, 4096);
                assert_eq!(local_path, None);
            }
            other => panic!("unexpected file content: {other:?}"),
        }

        match s.get_message_by_id("v1")?.unwrap().content {
            MessageContent::Video {
                duration_ms,
                preview_local_path,
                local_path,
                ..
            } => {
                assert_eq!(duration_ms, Some(15_000));
                assert_eq!(preview_local_path, None);
                assert_eq!(local_path, None);
            }
            other => panic!("unexpected video content: {other:?}"),
        }

        match s.get_message_by_id("i1")?.unwrap().content {
            MessageContent::Image { local_path, .. } => {
                assert_eq!(local_path, None);
            }
            other => panic!("unexpected image content: {other:?}"),
        }
        Ok(())
    }

    #[test]
    fn raw_media_meta_roundtrips_and_clears_on_unsend_and_clear_all() -> Result<()> {
        let mut s = SqliteStore::open_in_memory()?;
        s.upsert_chat(&sample_chat("c1", "Alice", 10))?;
        let file_msg = ChatMessage {
            id: "e2ee_1".into(),
            chat_mid: "c1".into(),
            sender_mid: "c1".into(),
            sender_name: None,
            is_outgoing: false,
            content: MessageContent::File {
                message_id: "e2ee_1".into(),
                file_name: "secret.pdf".into(),
                file_size: 999,
                local_path: Some(PathBuf::from("/cache/files/e2ee_1_secret.pdf")),
            },
            created_at: 100,
            is_e2ee: true,
            reply_to_message_id: None,
            is_unsent: false,
            reactions: vec![],
        };
        s.upsert_message(&file_msg)?;

        // Empty inputs are ignored.
        s.upsert_raw_media_meta("", "{\"t\":\"null\"}")?;
        s.upsert_raw_media_meta("e2ee_1", "   ")?;
        assert_eq!(s.get_raw_media_meta("e2ee_1")?, None);

        s.upsert_raw_media_meta("e2ee_1", "{\"t\":\"struct\",\"v\":{}}")?;
        assert_eq!(
            s.get_raw_media_meta("e2ee_1")?.as_deref(),
            Some("{\"t\":\"struct\",\"v\":{}}")
        );

        // Overwrite works.
        s.upsert_raw_media_meta("e2ee_1", "{\"t\":\"int\",\"v\":42}")?;
        assert_eq!(
            s.get_raw_media_meta("e2ee_1")?.as_deref(),
            Some("{\"t\":\"int\",\"v\":42}")
        );

        // Unsend removes both raw cache and media_local_path, and prevents re-insert.
        s.mark_message_unsent("e2ee_1")?;
        assert_eq!(s.get_raw_media_meta("e2ee_1")?, None);
        s.upsert_raw_media_meta("e2ee_1", "{\"t\":\"int\",\"v\":99}")?;
        assert_eq!(s.get_raw_media_meta("e2ee_1")?, None);
        match s.get_message_by_id("e2ee_1")?.unwrap().content {
            MessageContent::File { local_path, .. } => assert_eq!(local_path, None),
            other => panic!("unexpected content: {other:?}"),
        }

        // clear_all wipes media_raw_cache completely.
        s.upsert_raw_media_meta("other_1", "{\"t\":\"bool\",\"v\":true}")?;
        s.clear_all()?;
        assert_eq!(s.get_raw_media_meta("other_1")?, None);
        Ok(())
    }

    #[test]
    fn upsert_file_message_preserves_and_upgrades_file_meta_and_chat_preview() -> Result<()> {
        let mut s = SqliteStore::open_in_memory()?;
        s.upsert_chat(&sample_chat("c1", "Alice", 100))?;

        // (a) Empty echo must NOT overwrite existing file_name, file_size, or chat preview.
        let rich = ChatMessage {
            id: "f_keep".into(),
            chat_mid: "c1".into(),
            sender_mid: "u1".into(),
            sender_name: None,
            is_outgoing: false,
            content: MessageContent::File {
                message_id: "f_keep".into(),
                file_name: "proposal.pdf".into(),
                file_size: 8192,
                local_path: None,
            },
            created_at: 200,
            is_e2ee: true,
            reply_to_message_id: None,
            is_unsent: false,
            reactions: vec![],
        };
        s.upsert_message(&rich)?;

        let empty_echo = ChatMessage {
            content: MessageContent::File {
                message_id: "f_keep".into(),
                file_name: "   ".into(),
                file_size: 0,
                local_path: Some(PathBuf::from("/cache/files/f_keep.bin")),
            },
            ..rich.clone()
        };
        s.upsert_message(&empty_echo)?;

        match s.get_message_by_id("f_keep")?.unwrap().content {
            MessageContent::File {
                file_name,
                file_size,
                local_path,
                ..
            } => {
                assert_eq!(file_name, "proposal.pdf");
                assert_eq!(file_size, 8192);
                assert_eq!(local_path, Some(PathBuf::from("/cache/files/f_keep.bin")));
            }
            other => panic!("unexpected content: {other:?}"),
        }
        assert_eq!(
            s.get_chat("c1")?.unwrap().last_message_preview,
            "[ไฟล์] proposal.pdf"
        );

        // upsert_chat with generic "[ไฟล์]" at the same timestamp must not clobber richer preview.
        let mut stale_chat = sample_chat("c1", "Alice", 200);
        stale_chat.last_message_preview = "[ไฟล์]".into();
        s.upsert_chat(&stale_chat)?;
        assert_eq!(
            s.get_chat("c1")?.unwrap().last_message_preview,
            "[ไฟล์] proposal.pdf"
        );

        // (b) Real file_name arriving later upgrades an earlier empty File message & preview.
        let initial_empty = ChatMessage {
            id: "f_upgrade".into(),
            chat_mid: "c1".into(),
            sender_mid: "u1".into(),
            sender_name: None,
            is_outgoing: false,
            content: MessageContent::File {
                message_id: "f_upgrade".into(),
                file_name: String::new(),
                file_size: 0,
                local_path: None,
            },
            created_at: 300,
            is_e2ee: true,
            reply_to_message_id: None,
            is_unsent: false,
            reactions: vec![],
        };
        s.upsert_message(&initial_empty)?;
        assert_eq!(s.get_chat("c1")?.unwrap().last_message_preview, "[ไฟล์]");

        let upgraded = ChatMessage {
            content: MessageContent::File {
                message_id: "f_upgrade".into(),
                file_name: "รายงาน.xlsx".into(),
                file_size: 2048,
                local_path: None,
            },
            ..initial_empty
        };
        s.upsert_message(&upgraded)?;

        match s.get_message_by_id("f_upgrade")?.unwrap().content {
            MessageContent::File {
                file_name,
                file_size,
                ..
            } => {
                assert_eq!(file_name, "รายงาน.xlsx");
                assert_eq!(file_size, 2048);
            }
            other => panic!("unexpected content: {other:?}"),
        }
        assert_eq!(
            s.get_chat("c1")?.unwrap().last_message_preview,
            "[ไฟล์] รายงาน.xlsx"
        );
        Ok(())
    }

    #[test]
    fn mark_message_unsent_is_atomic_returns_media_paths_and_blocks_resurrection() -> Result<()> {
        let mut s = SqliteStore::open_in_memory()?;
        s.upsert_chat(&sample_chat("c1", "Alice", 10))?;

        let vid_path = PathBuf::from("/cache/files/v1.mp4");
        let prev_path = PathBuf::from("/cache/images/vprev_v1.jpg");
        let vid_msg = ChatMessage {
            id: "v1".into(),
            chat_mid: "c1".into(),
            sender_mid: "u1".into(),
            sender_name: Some("Alice".into()),
            is_outgoing: false,
            content: MessageContent::Video {
                message_id: "v1".into(),
                duration_ms: Some(15_000),
                preview_local_path: Some(prev_path.clone()),
                local_path: Some(vid_path.clone()),
            },
            created_at: 500,
            is_e2ee: true,
            reply_to_message_id: None,
            is_unsent: false,
            reactions: vec![MessageReaction {
                reactor_mid: "u2".into(),
                kind: ReactionKind::Love,
            }],
        };
        s.upsert_message(&vid_msg)?;
        s.upsert_raw_media_meta("v1", r#"{"t":"null"}"#)?;

        let (chat_mid, paths) = s.mark_message_unsent_returning_media_paths("v1")?;
        assert_eq!(chat_mid.as_deref(), Some("c1"));
        assert!(paths.contains(&vid_path));
        assert!(paths.contains(&prev_path));
        assert!(s.list_message_reactions("v1")?.is_empty());
        assert!(s.get_raw_media_meta("v1")?.is_none());
        assert_eq!(
            s.get_chat("c1")?.unwrap().last_message_preview,
            "ยกเลิกข้อความแล้ว"
        );

        // Stale resync with is_unsent = false, reactions, local_path, and preview MUST NOT resurrect anything.
        let stale_resync = ChatMessage {
            id: "v1".into(),
            chat_mid: "c1".into(),
            sender_mid: "u1".into(),
            sender_name: Some("Alice".into()),
            is_outgoing: false,
            content: MessageContent::Text("ความลับที่ถูกยกเลิกไปแล้ว".into()),
            created_at: 500,
            is_e2ee: true,
            reply_to_message_id: None,
            is_unsent: false,
            reactions: vec![MessageReaction {
                reactor_mid: "u3".into(),
                kind: ReactionKind::Nice,
            }],
        };
        s.upsert_message(&stale_resync)?;
        // Also attempt stale video resync with media_local_path.
        s.upsert_message(&vid_msg)?;
        s.update_media_local_path("v1", &vid_path)?;
        s.update_video_preview_path("v1", &prev_path)?;

        let loaded = s.get_message_by_id("v1")?.unwrap();
        assert!(loaded.is_unsent);
        assert!(loaded.reactions.is_empty());
        match loaded.content {
            MessageContent::Video {
                local_path,
                preview_local_path,
                ..
            } => {
                assert_eq!(local_path, None);
                assert_eq!(preview_local_path, None);
            }
            MessageContent::Text(ref t) => assert!(t.is_empty()),
            other => panic!("unexpected content: {other:?}"),
        }
        assert!(s.search_messages("ความลับที่ถูกยกเลิก", 10)?.is_empty());
        assert_eq!(
            s.get_chat("c1")?.unwrap().last_message_preview,
            "ยกเลิกข้อความแล้ว"
        );

        // upsert_chat at equal timestamp must preserve 'ยกเลิกข้อความแล้ว'.
        let mut stale_chat = sample_chat("c1", "Alice", 500);
        stale_chat.last_message_preview = "ความลับเก่า".into();
        s.upsert_chat(&stale_chat)?;
        assert_eq!(
            s.get_chat("c1")?.unwrap().last_message_preview,
            "ยกเลิกข้อความแล้ว"
        );

        Ok(())
    }

    #[test]
    fn legacy_db_migration_without_is_unsent_and_fts_rebuilds_search_index() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let db_path = tmp.path().join("legacy_v0.db");

        // Simulate a legacy DB missing `is_muted`, `is_favorite`, `extra_json`,
        // `reply_to_message_id`, `is_unsent`, and FTS5 tables/triggers.
        {
            let conn = Connection::open(&db_path)?;
            conn.execute_batch(
                "CREATE TABLE chats (
                    chat_mid TEXT PRIMARY KEY,
                    name TEXT NOT NULL,
                    chat_type TEXT NOT NULL DEFAULT 'user',
                    avatar_url TEXT,
                    avatar_local_path TEXT,
                    last_message_preview TEXT NOT NULL DEFAULT '',
                    last_message_at INTEGER NOT NULL DEFAULT 0,
                    unread_count INTEGER NOT NULL DEFAULT 0,
                    is_e2ee_enabled INTEGER NOT NULL DEFAULT 0
                );
                CREATE TABLE messages (
                    id TEXT PRIMARY KEY,
                    chat_mid TEXT NOT NULL,
                    sender_mid TEXT NOT NULL,
                    sender_name TEXT,
                    is_outgoing INTEGER NOT NULL DEFAULT 0,
                    content_type TEXT NOT NULL,
                    text_body TEXT NOT NULL DEFAULT '',
                    media_local_path TEXT,
                    sticker_package_id TEXT,
                    sticker_id TEXT,
                    created_at INTEGER NOT NULL,
                    is_e2ee INTEGER NOT NULL DEFAULT 0
                );
                INSERT INTO chats (chat_mid, name, last_message_preview, last_message_at)
                VALUES ('u_legacy', 'เพื่อนเก่า', 'ข้อความดั้งเดิมก่อนอัปเกรด', 100);
                INSERT INTO messages (id, chat_mid, sender_mid, sender_name, content_type, text_body, created_at)
                VALUES ('m_legacy_1', 'u_legacy', 'u_legacy', 'เพื่อนเก่า', 'text', 'ข้อความดั้งเดิมก่อนอัปเกรดระบบค้นหา', 100);",
            )?;
        }

        // Opening must migrate columns BEFORE creating is_unsent triggers AND rebuild FTS5.
        let mut store = SqliteStore::open(&db_path)?;
        assert_eq!(
            store.get_meta(FTS5_REBUILT_META_KEY)?.as_deref(),
            Some("1")
        );

        // Pre-existing Thai message must be immediately searchable via FTS5 trigram.
        let hits = store.search_messages("ดั้งเดิมก่อนอัปเกรด", 10)?;
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].message_id, "m_legacy_1");

        // Post-migration triggers (`clear_unsent_bookmarks`) must work on migrated messages.
        store.set_saved_message("me", "m_legacy_1", true)?;
        assert_eq!(store.saved_messages("me")?.len(), 1);
        store.mark_message_unsent("m_legacy_1")?;
        assert!(store.saved_messages("me")?.is_empty());

        Ok(())
    }

    #[test]
    fn upsert_message_infers_group_and_room_chat_type_without_sender_name_collision() -> Result<()>
    {
        let mut store = SqliteStore::open_in_memory()?;

        store.upsert_message(&ChatMessage {
            id: "m_grp".into(),
            chat_mid: "c_rust_group".into(),
            sender_mid: "u_somchai".into(),
            sender_name: Some("สมชาย".into()),
            is_outgoing: false,
            content: MessageContent::Text("สวัสดีกลุ่ม".into()),
            created_at: 100,
            is_e2ee: true,
            reply_to_message_id: None,
            is_unsent: false,
            reactions: vec![],
        })?;
        store.upsert_message(&ChatMessage {
            id: "m_room".into(),
            chat_mid: "r_multi_room".into(),
            sender_mid: "u_mint".into(),
            sender_name: Some("น้องมิ้นท์".into()),
            is_outgoing: false,
            content: MessageContent::Text("สวัสดีห้อง".into()),
            created_at: 101,
            is_e2ee: false,
            reply_to_message_id: None,
            is_unsent: false,
            reactions: vec![],
        })?;
        store.upsert_message(&ChatMessage {
            id: "m_user".into(),
            chat_mid: "u_alice".into(),
            sender_mid: "u_alice".into(),
            sender_name: Some("Alice".into()),
            is_outgoing: false,
            content: MessageContent::Text("hi".into()),
            created_at: 102,
            is_e2ee: false,
            reply_to_message_id: None,
            is_unsent: false,
            reactions: vec![],
        })?;

        let grp = store.get_chat("c_rust_group")?.unwrap();
        assert_eq!(grp.chat_type, ChatType::Group);
        assert_eq!(grp.name, "c_rust_group");

        let room = store.get_chat("r_multi_room")?.unwrap();
        assert_eq!(room.chat_type, ChatType::Room);
        assert_eq!(room.name, "r_multi_room");

        let user = store.get_chat("u_alice")?.unwrap();
        assert_eq!(user.chat_type, ChatType::User);
        assert_eq!(user.name, "Alice");

        // Monotonic is_e2ee_enabled on upsert_chat: never downgrades from true to false.
        let mut stale_grp = grp.clone();
        stale_grp.is_e2ee_enabled = false;
        store.upsert_chat(&stale_grp)?;
        assert!(store.get_chat("c_rust_group")?.unwrap().is_e2ee_enabled);

        Ok(())
    }

    #[test]
    fn upsert_read_receipt_never_moves_watermark_backward() -> Result<()> {
        let store = SqliteStore::open_in_memory()?;
        store.upsert_chat(&sample_chat("u_alice", "Alice", 100))?;

        store.upsert_read_receipt(&ReadReceipt {
            chat_mid: "u_alice".into(),
            reader_mid: "u_alice".into(),
            last_read_message_id: "200".into(),
            read_at: 5000,
        })?;
        // Older numeric message ID must NOT regress watermark even with newer timestamp.
        store.upsert_read_receipt(&ReadReceipt {
            chat_mid: "u_alice".into(),
            reader_mid: "u_alice".into(),
            last_read_message_id: "150".into(),
            read_at: 9999,
        })?;
        let receipts = store.list_read_receipts("u_alice")?;
        assert_eq!(receipts[0].last_read_message_id, "200");
        assert_eq!(receipts[0].read_at, 5000);

        // Same numeric ID with older timestamp must NOT regress.
        store.upsert_read_receipt(&ReadReceipt {
            chat_mid: "u_alice".into(),
            reader_mid: "u_alice".into(),
            last_read_message_id: "200".into(),
            read_at: 4000,
        })?;
        let receipts = store.list_read_receipts("u_alice")?;
        assert_eq!(receipts[0].read_at, 5000);

        // Newer numeric ID advances watermark.
        store.upsert_read_receipt(&ReadReceipt {
            chat_mid: "u_alice".into(),
            reader_mid: "u_alice".into(),
            last_read_message_id: "250".into(),
            read_at: 4500,
        })?;
        let receipts = store.list_read_receipts("u_alice")?;
        assert_eq!(receipts[0].last_read_message_id, "250");
        assert_eq!(receipts[0].read_at, 4500);

        // Non-numeric IDs compare by timestamp.
        store.upsert_read_receipt(&ReadReceipt {
            chat_mid: "u_alice".into(),
            reader_mid: "u_bob".into(),
            last_read_message_id: "msg_b".into(),
            read_at: 2000,
        })?;
        store.upsert_read_receipt(&ReadReceipt {
            chat_mid: "u_alice".into(),
            reader_mid: "u_bob".into(),
            last_read_message_id: "msg_a".into(),
            read_at: 1000,
        })?;
        let bob = store
            .list_read_receipts("u_alice")?
            .into_iter()
            .find(|r| r.reader_mid == "u_bob")
            .unwrap();
        assert_eq!(bob.last_read_message_id, "msg_b");
        assert_eq!(bob.read_at, 2000);

        Ok(())
    }

    #[test]
    fn export_chat_handles_bare_relative_filename_and_empty_chat_name_and_saved_messages() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let db_path = tmp.path().join("export.db");
        let mut store = SqliteStore::open(&db_path)?;
        store.upsert_chat(&sample_chat("u_unnamed", "", 100))?;
        store.upsert_message(&sample_text_msg("m1", "u_unnamed", "สวัสดีโลก", 100))?;
        store.set_saved_message("me", "m1", true)?;

        // saved_messages must fall back to chat_mid when chat name is empty.
        let saved = store.saved_messages("me")?;
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].chat_name, "u_unnamed");

        // export_chat with empty chat name + bare relative path (parent == "") must succeed.
        struct CwdGuard(PathBuf);
        impl Drop for CwdGuard {
            fn drop(&mut self) {
                let _ = std::env::set_current_dir(&self.0);
            }
        }
        let orig_cwd = std::env::current_dir()?;
        std::env::set_current_dir(tmp.path())?;
        let _restore = CwdGuard(orig_cwd);

        let count = store.export_chat(
            "u_unnamed",
            crate::domain::ExportFormat::Text,
            Path::new("bare_export.txt"),
        )?;
        assert_eq!(count, 1);
        let content = std::fs::read_to_string(tmp.path().join("bare_export.txt"))?;
        assert!(content.contains("LINE_NUX · u_unnamed"));
        assert!(content.contains("สวัสดีโลก"));

        // Non-existent chat still returns error.
        assert!(store
            .export_chat(
                "u_missing",
                crate::domain::ExportFormat::Text,
                Path::new("missing.txt")
            )
            .is_err());

        Ok(())
    }
}
