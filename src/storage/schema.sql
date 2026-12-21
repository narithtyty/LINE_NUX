PRAGMA foreign_keys = ON;

CREATE TABLE IF NOT EXISTS app_meta (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS chats (
    chat_mid TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    chat_type TEXT NOT NULL DEFAULT 'user',
    avatar_url TEXT,
    avatar_local_path TEXT,
    last_message_preview TEXT NOT NULL DEFAULT '',
    last_message_at INTEGER NOT NULL DEFAULT 0,
    unread_count INTEGER NOT NULL DEFAULT 0,
    is_e2ee_enabled INTEGER NOT NULL DEFAULT 0,
    is_muted INTEGER NOT NULL DEFAULT 0,
    is_favorite INTEGER NOT NULL DEFAULT 0
);

CREATE INDEX IF NOT EXISTS idx_chats_last_message_at
    ON chats(last_message_at DESC);

CREATE TABLE IF NOT EXISTS contacts (
    mid TEXT PRIMARY KEY,
    display_name TEXT NOT NULL,
    picture_path TEXT
);

CREATE TABLE IF NOT EXISTS messages (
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
    extra_json TEXT,
    reply_to_message_id TEXT,
    is_unsent INTEGER NOT NULL DEFAULT 0,
    created_at INTEGER NOT NULL,
    is_e2ee INTEGER NOT NULL DEFAULT 0,
    FOREIGN KEY (chat_mid) REFERENCES chats(chat_mid) ON DELETE CASCADE
);

CREATE INDEX IF NOT EXISTS idx_messages_chat_time
    ON messages(chat_mid, created_at DESC);

CREATE VIRTUAL TABLE IF NOT EXISTS messages_fts USING fts5(
    text_body,
    content='messages',
    content_rowid='rowid',
    tokenize='trigram'
);

CREATE TRIGGER IF NOT EXISTS messages_ai AFTER INSERT ON messages BEGIN
    INSERT INTO messages_fts(rowid, text_body)
    VALUES (new.rowid, new.text_body);
END;

CREATE TRIGGER IF NOT EXISTS messages_ad AFTER DELETE ON messages BEGIN
    INSERT INTO messages_fts(messages_fts, rowid, text_body)
    VALUES ('delete', old.rowid, old.text_body);
END;

CREATE TRIGGER IF NOT EXISTS messages_au AFTER UPDATE OF text_body ON messages BEGIN
    INSERT INTO messages_fts(messages_fts, rowid, text_body)
    VALUES ('delete', old.rowid, old.text_body);
    INSERT INTO messages_fts(rowid, text_body)
    VALUES (new.rowid, new.text_body);
END;

CREATE TABLE IF NOT EXISTS read_receipts (
    chat_mid TEXT NOT NULL,
    reader_mid TEXT NOT NULL,
    last_read_message_id TEXT NOT NULL,
    read_at INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (chat_mid, reader_mid),
    FOREIGN KEY (chat_mid) REFERENCES chats(chat_mid) ON DELETE CASCADE
);

CREATE TABLE IF NOT EXISTS message_reactions (
    message_id TEXT NOT NULL,
    reactor_mid TEXT NOT NULL,
    reaction_type TEXT NOT NULL,
    updated_at INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (message_id, reactor_mid),
    FOREIGN KEY (message_id) REFERENCES messages(id) ON DELETE CASCADE
);

CREATE TABLE IF NOT EXISTS chat_drafts (
    account TEXT NOT NULL,
    chat_mid TEXT NOT NULL,
    body TEXT NOT NULL,
    PRIMARY KEY (account, chat_mid)
);

CREATE TABLE IF NOT EXISTS text_outbox (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    account TEXT NOT NULL,
    chat_mid TEXT NOT NULL,
    body TEXT NOT NULL,
    reply_id TEXT,
    sending INTEGER NOT NULL DEFAULT 1
);

CREATE TABLE IF NOT EXISTS saved_messages (
    account TEXT NOT NULL,
    message_id TEXT NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
    PRIMARY KEY(account, message_id)
);

CREATE TRIGGER IF NOT EXISTS clear_unsent_bookmarks AFTER UPDATE OF is_unsent ON messages
WHEN new.is_unsent = 1
BEGIN
    DELETE FROM saved_messages WHERE message_id = new.id;
END;

CREATE TABLE IF NOT EXISTS automation_jobs (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    account TEXT NOT NULL,
    kind TEXT NOT NULL CHECK(kind IN ('scheduled','offline','reminder')),
    chat_mid TEXT NOT NULL,
    body TEXT NOT NULL,
    reference_id TEXT,
    due INTEGER NOT NULL,
    fired INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS idx_automation_due ON automation_jobs(account, fired, due, id);
CREATE INDEX IF NOT EXISTS idx_reminder_message ON automation_jobs(reference_id) WHERE kind='reminder';

CREATE TRIGGER IF NOT EXISTS clear_unsent_reminders AFTER UPDATE OF is_unsent ON messages
WHEN new.is_unsent=1
BEGIN
    DELETE FROM automation_jobs WHERE kind='reminder' AND reference_id=new.id;
END;

CREATE TABLE IF NOT EXISTS reply_cooldowns (
    account TEXT NOT NULL,
    chat_mid TEXT NOT NULL,
    last_reply INTEGER NOT NULL,
    PRIMARY KEY(account,chat_mid)
);
