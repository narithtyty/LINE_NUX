use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use rusqlite::{params, Connection, OptionalExtension, Row};

use crate::domain::{
    extract_flex_plain_text, format_call_label, ChatMessage, ChatSummary, ChatType, MessageContent,
    MessageReaction, ReactionKind, ReadReceipt, SearchHit,
};

const SCHEMA_SQL: &str = include_str!("schema.sql");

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

    /// Insert or update a single message (idempotent on `id`).
    pub fn upsert_message(&self, msg: &ChatMessage) -> Result<()> {
        upsert_message_with_conn(&self.conn, msg)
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

    /// Mark a message as unsent, stripping its searchable text/extra payload and reactions,
    /// and updating the parent chat's preview if it was the latest message in that chat.
    ///
    /// Returns the parent `chat_mid` if the message existed locally.
    pub fn mark_message_unsent(&self, message_id: &str) -> Result<Option<String>> {
        let Some(chat_mid) = self.get_message_chat_mid(message_id)? else {
            return Ok(None);
        };

        self.conn.execute(
            "UPDATE messages
             SET is_unsent = 1, text_body = '', extra_json = NULL
             WHERE id = ?1",
            params![message_id],
        )?;
        self.conn.execute(
            "DELETE FROM message_reactions WHERE message_id = ?1",
            params![message_id],
        )?;

        let latest_id: Option<String> = self
            .conn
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
            self.conn.execute(
                "UPDATE chats
                 SET last_message_preview = 'ยกเลิกข้อความแล้ว'
                 WHERE chat_mid = ?1",
                params![chat_mid],
            )?;
        }

        Ok(Some(chat_mid))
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

    /// Record the cached local file path for a downloaded media message.
    pub fn update_media_local_path(&self, message_id: &str, path: &Path) -> Result<()> {
        let path_str = path.to_string_lossy();
        self.conn.execute(
            "UPDATE messages SET media_local_path = ?1 WHERE id = ?2",
            params![path_str.as_ref(), message_id],
        )?;
        Ok(())
    }

    /// Record the cached video thumbnail preview path inside `extra_json` for `message_id`.
    pub fn update_video_preview_path(&self, message_id: &str, preview_path: &Path) -> Result<()> {
        let existing_raw: Option<String> = self
            .conn
            .query_row(
                "SELECT extra_json FROM messages WHERE id = ?1",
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
            "UPDATE messages SET extra_json = ?1 WHERE id = ?2",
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

    /// Delete all persisted application data (used on logout).
    pub fn clear_all(&mut self) -> Result<()> {
        let tx = self.conn.transaction()?;
        tx.execute("DELETE FROM message_reactions", [])?;
        tx.execute("DELETE FROM read_receipts", [])?;
        tx.execute("DELETE FROM messages", [])?;
        tx.execute("DELETE FROM chats", [])?;
        tx.execute("DELETE FROM contacts", [])?;
        tx.execute("DELETE FROM app_meta", [])?;
        tx.commit()?;
        Ok(())
    }
}

fn upsert_read_receipt_with_conn(conn: &Connection, receipt: &ReadReceipt) -> Result<()> {
    if receipt.chat_mid.trim().is_empty()
        || receipt.reader_mid.trim().is_empty()
        || receipt.last_read_message_id.trim().is_empty()
    {
        return Ok(());
    }
    conn.execute(
        "INSERT OR IGNORE INTO chats (
             chat_mid, name, chat_type, last_message_preview, last_message_at,
             unread_count, is_e2ee_enabled
         )
         VALUES (?1, ?1, 'user', '', 0, 0, 0)",
        params![receipt.chat_mid],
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
                 WHEN excluded.last_message_at >= chats.last_message_at
                 THEN excluded.last_message_preview
                 ELSE chats.last_message_preview
             END,
             last_message_at = MAX(chats.last_message_at, excluded.last_message_at),
             unread_count = excluded.unread_count,
             is_e2ee_enabled = excluded.is_e2ee_enabled,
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
    let preview = msg.content.preview_text();
    conn.execute(
        "INSERT OR IGNORE INTO chats (
             chat_mid, name, chat_type, last_message_preview, last_message_at,
             unread_count, is_e2ee_enabled
         )
         VALUES (?1, ?2, 'user', ?3, ?4, 0, ?5)",
        params![
            msg.chat_mid,
            msg.sender_name.as_deref().unwrap_or(&msg.chat_mid),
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
            let extra = serde_json::json!({
                "file_name": file_name,
                "file_size": file_size,
            })
            .to_string();
            (
                file_name.clone(),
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

    let effective_text_body = if msg.is_unsent {
        String::new()
    } else {
        text_body
    };
    let effective_extra_json = if msg.is_unsent { None } else { extra_json };
    let effective_preview = if msg.is_unsent {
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
             media_local_path = COALESCE(excluded.media_local_path, messages.media_local_path),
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
            media_local_path,
            sticker_package_id,
            sticker_id,
            effective_extra_json,
            msg.reply_to_message_id,
            i64::from(msg.is_unsent),
            msg.created_at,
            i64::from(msg.is_e2ee),
        ],
    )?;

    if !msg.is_unsent && !msg.reactions.is_empty() {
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
        let store = SqliteStore::open_in_memory()?;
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
        let store = SqliteStore::open_in_memory()?;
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
        let store = SqliteStore::open_in_memory()?;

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
        let store = SqliteStore::open(&db_path)?;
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
        let store = SqliteStore::open_in_memory()?;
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
}
