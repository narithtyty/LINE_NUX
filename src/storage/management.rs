use super::{escape_like, map_message_row, SqliteStore};
use crate::domain::{ChatMessage, ExportFormat, MessageFilter, PAGE};
use anyhow::Result;
use chrono::{Local, TimeZone};
use rusqlite::params;
use std::io::Write;
use std::path::Path;

const COLUMNS: &str =
    "id,chat_mid,sender_mid,sender_name,is_outgoing,content_type,text_body,media_local_path,
sticker_package_id,sticker_id,created_at,is_e2ee,extra_json,reply_to_message_id,is_unsent";

fn escape_html(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

impl SqliteStore {
    pub fn open_read_only(path: &Path) -> Result<Self> {
        let conn = rusqlite::Connection::open_with_flags(
            path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        Ok(Self { conn })
    }

    pub fn browse_messages(&self, f: &MessageFilter) -> Result<Vec<ChatMessage>> {
        let query = f.query.trim();
        let sender = format!("%{}%", escape_like(f.sender.trim()));
        let (time, id) = f
            .before
            .as_ref()
            .map(|(t, id)| (Some(*t), id.as_str()))
            .unwrap_or((None, ""));
        // Both clauses are fixed SQL. User input is always bound as a parameter.
        let (predicate, pattern) = if query.chars().count() >= 3 {
            (
                "rowid IN (SELECT rowid FROM messages_fts WHERE messages_fts MATCH ?10)",
                format!("\"{}\"", query.replace('"', "\"\"")),
            )
        } else {
            (
                r"text_body LIKE ?10 ESCAPE '\'",
                format!("%{}%", escape_like(query)),
            )
        };
        let sql = format!(
            r"SELECT {COLUMNS} FROM messages WHERE is_unsent=0
            AND (?1 IS NULL OR chat_mid=?1)
            AND (?2='' OR content_type=?2)
            AND (NOT ?3 OR content_type IN ('image','video','audio','file'))
            AND (?4 IS NULL OR created_at>=?4) AND (?5 IS NULL OR created_at<?5)
            AND (?6 IS NULL OR (created_at,id)<(?6,?7))
            AND (sender_mid LIKE ?8 ESCAPE '\' OR sender_name LIKE ?8 ESCAPE '\' OR (is_outgoing=1 AND 'ฉัน' LIKE ?8 ESCAPE '\'))
            AND {predicate}
            ORDER BY created_at DESC,id DESC LIMIT ?9"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(
            params![
                f.room,
                f.kind,
                f.gallery,
                f.from,
                f.until,
                time,
                id,
                sender,
                (PAGE + 1) as i64,
                pattern
            ],
            map_message_row,
        )?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn export_chat(&self, mid: &str, format: ExportFormat, path: &Path) -> Result<usize> {
        let chat = self
            .get_chat(mid)?
            .ok_or_else(|| anyhow::anyhow!("ไม่พบห้องแชต"))?;
        let name = if chat.name.trim().is_empty() {
            mid.to_string()
        } else {
            chat.name
        };
        let parent = match path.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => Path::new("."),
        };
        let mut file = tempfile::NamedTempFile::new_in(parent)?;
        let count = self.write_history(mid, &name, format, file.as_file_mut())?;
        file.as_file().sync_all()?;
        file.persist_noclobber(path)?;
        Ok(count)
    }

    fn write_history(
        &self,
        mid: &str,
        name: &str,
        format: ExportFormat,
        output: &mut impl Write,
    ) -> Result<usize> {
        use ExportFormat::*;
        let mut out = std::io::BufWriter::new(output);
        match format {
            Text=>writeln!(out,"LINE_NUX · {name}")?,
            Html=>writeln!(out,"<!doctype html><html lang=\"th\"><meta charset=\"utf-8\"><title>{0}</title><style>body{{font:16px/1.6 sans-serif;max-width:48rem;margin:2rem auto;padding:1rem}}article{{border-bottom:1px solid #ddd}}p{{white-space:pre-wrap;overflow-wrap:anywhere}}time{{color:#536575}}</style><body><h1>{0}</h1>",escape_html(name))?,
            Json=>write!(out,"{{\"chat\":{},\"messages\":[",serde_json::to_string(name)?)?,
        }
        let sql = format!(
            "SELECT {COLUMNS} FROM messages WHERE chat_mid=?1 AND is_unsent=0 ORDER BY created_at,id"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let mut count = 0;
        for row in stmt.query_map([mid], map_message_row)? {
            let m = row?;
            let date = Local
                .timestamp_millis_opt(m.created_at)
                .single()
                .map(|dt| dt.to_rfc3339())
                .unwrap_or_else(|| m.created_at.to_string());
            let sender = if m.is_outgoing {
                "ฉัน"
            } else {
                m.sender_name.as_deref().unwrap_or("ไม่ทราบชื่อ")
            };
            let text = m.content.preview_text();
            match format {
                Text => writeln!(out, "[{date}] {sender}: {text}")?,
                Html => writeln!(
                    out,
                    "<article><time>{date}</time> <b>{}</b><p>{}</p></article>",
                    escape_html(sender),
                    escape_html(&text)
                )?,
                Json => {
                    if count > 0 {
                        write!(out, ",")?;
                    }
                    serde_json::to_writer(
                        &mut out,
                        &serde_json::json!({"time":date,"sender":sender,"outgoing":m.is_outgoing,"type":m.content.content_type_str(),"text":text}),
                    )?;
                }
            }
            count += 1;
        }
        match format {
            Json => write!(out, "]}}")?,
            Html => writeln!(out, "</body></html>")?,
            Text => {}
        }
        out.flush()?;
        Ok(count)
    }
}
