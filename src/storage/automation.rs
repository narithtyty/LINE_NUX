use super::SqliteStore;
use crate::domain::{automation::*, ChatMessage, ChatType, MessageContent, PendingText};
use anyhow::{ensure, Context, Result};
use rusqlite::{params, OptionalExtension, Transaction, TransactionBehavior};

pub(crate) struct Due {
    pub reminders: Vec<String>,
    pub pending: Option<PendingText>,
}

fn stage(
    tx: &Transaction<'_>,
    account: &str,
    chat_mid: String,
    text: String,
    reply: Option<String>,
) -> Result<PendingText> {
    // Moving to the outbox marks a possible network attempt. Never clear the user's live draft here.
    tx.execute(
        "INSERT INTO text_outbox(account,chat_mid,body,reply_id) VALUES(?1,?2,?3,?4)",
        params![account, chat_mid, text, reply],
    )?;
    Ok(PendingText {
        id: tx.last_insert_rowid(),
        chat_mid,
        text,
        reply_to_message_id: reply,
        sending: true,
    })
}

impl SqliteStore {
    pub(crate) fn preferences(&self, account: &str) -> Result<Preferences> {
        Ok(match self.get_meta(&format!("automation_v1:{account}"))? {
            Some(raw) => serde_json::from_str(&raw)?,
            None => Preferences::default(),
        })
    }

    pub(crate) fn automation(&self, account: &str) -> Result<Snapshot> {
        let prefs = self.preferences(account)?;
        let mut stmt=self.conn.prepare("SELECT id,kind,chat_mid,body,reference_id,due,fired FROM automation_jobs WHERE account=?1 ORDER BY due,id")?;
        let rows = stmt.query_map([account], |r| {
            let kind = match r.get::<_, String>(1)?.as_str() {
                "scheduled" => JobKind::Scheduled,
                "offline" => JobKind::Offline,
                _ => JobKind::Reminder,
            };
            Ok(Job {
                id: r.get(0)?,
                kind,
                chat_mid: r.get(2)?,
                body: r.get(3)?,
                reference: r.get(4)?,
                due: r.get(5)?,
                fired: r.get(6)?,
            })
        })?;
        Ok(Snapshot {
            prefs,
            jobs: rows.collect::<rusqlite::Result<_>>()?,
        })
    }

    pub(crate) fn change_automation(&self, account: &str, change: Change, now: i64) -> Result<()> {
        match change {
            Change::Schedule {
                chat_mid,
                body,
                due,
            } => {
                ensure!(due > now, "โปรดเลือกเวลาในอนาคต");
                ensure!(!body.trim().is_empty(), "กรอกข้อความที่จะส่ง");
                ensure!(self.get_chat(&chat_mid)?.is_some(), "ไม่พบห้องปลายทาง");
                self.conn.execute("INSERT INTO automation_jobs(account,kind,chat_mid,body,due) VALUES(?1,'scheduled',?2,?3,?4)",params![account,chat_mid,body,due])?;
            }
            Change::Remind {
                chat_mid,
                message_id,
                due,
            } => {
                ensure!(due > now, "โปรดเลือกเวลาในอนาคต");
                let msg = self
                    .get_message_by_id(&message_id)?
                    .filter(|m| m.chat_mid == chat_mid && !m.is_unsent)
                    .context("ไม่พบข้อความต้นทาง")?;
                let preview: String = msg.content.preview_text().chars().take(120).collect();
                self.conn.execute("INSERT INTO automation_jobs(account,kind,chat_mid,body,reference_id,due) VALUES(?1,'reminder',?2,?3,?4,?5)",params![account,chat_mid,preview,message_id,due])?;
            }
            Change::Remove(id) => {
                ensure!(
                    self.conn.execute(
                        "DELETE FROM automation_jobs WHERE id=?1 AND account=?2",
                        params![id, account]
                    )? == 1,
                    "รายการนี้ถูกประมวลผลแล้ว"
                );
            }
            Change::Reply { chat_mid, rule } => {
                let mut prefs = self.preferences(account)?;
                if let Some(rule) = rule {
                    ensure!(self.get_chat(&chat_mid)?.is_some_and(|c|c.chat_type==ChatType::User && c.chat_mid!=account),"เลือกแชตส่วนตัวเท่านั้น");
                    ensure!(
                        !rule.keyword.trim().is_empty() && !rule.text.trim().is_empty(),
                        "กรอกคำสำคัญและข้อความตอบกลับ"
                    );
                    prefs.rules.insert(chat_mid, rule);
                } else {
                    prefs.rules.remove(&chat_mid);
                }
                self.set_meta(
                    &format!("automation_v1:{account}"),
                    &serde_json::to_string(&prefs)?,
                )?;
            }
            Change::Quiet(quiet) => {
                ensure!(
                    !quiet.period.is_some_and(|(a, b)| a == b),
                    "เวลาเริ่มและสิ้นสุดต้องต่างกัน"
                );
                let mut prefs = self.preferences(account)?;
                prefs.quiet = quiet;
                self.set_meta(
                    &format!("automation_v1:{account}"),
                    &serde_json::to_string(&prefs)?,
                )?;
            }
        }
        Ok(())
    }

    pub(crate) fn queue_offline(
        &mut self,
        account: &str,
        mid: &str,
        body: &str,
        reply: Option<&str>,
        now: i64,
    ) -> Result<()> {
        ensure!(!body.trim().is_empty(), "ข้อความว่าง");
        let tx = self.conn.transaction()?;
        tx.execute("INSERT INTO automation_jobs(account,kind,chat_mid,body,reference_id,due) VALUES(?1,'offline',?2,?3,?4,?5)",params![account,mid,body,reply,now])?;
        tx.execute(
            "DELETE FROM chat_drafts WHERE account=?1 AND chat_mid=?2",
            params![account, mid],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn take_due(
        &mut self,
        account: &str,
        now: i64,
        online: bool,
        deliver_reminders: bool,
    ) -> Result<Option<Due>> {
        let ready: bool = self.conn.query_row(
            "SELECT EXISTS(
                SELECT 1 FROM automation_jobs
                WHERE account=?1 AND fired=0 AND due<=?2
                  AND ((?3 AND kind IN ('scheduled','offline')) OR (?4 AND kind='reminder'))
            )",
            params![account, now, online, deliver_reminders],
            |r| r.get(0),
        )?;
        if !ready {
            return Ok(None);
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let reminders = if deliver_reminders {
            let mut stmt=tx.prepare("UPDATE automation_jobs SET fired=1 WHERE account=?1 AND kind='reminder' AND fired=0 AND due<=?2 RETURNING chat_mid")?;
            let rows = stmt.query_map(params![account, now], |r| r.get(0))?;
            rows.collect::<rusqlite::Result<Vec<String>>>()?
        } else {
            Vec::new()
        };
        let mut pending = None;
        if online {
            // Claim at most one queued text per tick. Wait for any earlier send to finish.
            let job=tx.query_row("DELETE FROM automation_jobs WHERE id=(
                SELECT id FROM automation_jobs WHERE account=?1 AND kind IN ('scheduled','offline') AND due<=?2
                AND NOT EXISTS(SELECT 1 FROM text_outbox WHERE account=?1 AND sending=1)
                ORDER BY due,id LIMIT 1) RETURNING chat_mid,body,reference_id",params![account,now],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).optional()?;
            if let Some((mid, text, reply)) = job {
                pending = Some(stage(&tx, account, mid, text, reply)?);
            }
        }
        tx.commit()?;
        Ok((!reminders.is_empty() || pending.is_some()).then_some(Due { reminders, pending }))
    }

    pub(crate) fn auto_reply(
        &mut self,
        account: &str,
        prefs: &Preferences,
        msg: &ChatMessage,
        now: i64,
    ) -> Result<Option<PendingText>> {
        let Some(rule) = prefs.rules.get(&msg.chat_mid) else {
            return Ok(None);
        };
        let MessageContent::Text(text) = &msg.content else {
            return Ok(None);
        };
        if msg.is_outgoing
            || msg.is_unsent
            || msg.id.is_empty()
            || msg.sender_mid != msg.chat_mid
            || msg.sender_mid == account
            || msg.created_at.abs_diff(now) > 300_000
            || rule.keyword.trim().is_empty()
            || !text
                .to_lowercase()
                .contains(&rule.keyword.trim().to_lowercase())
            || !self
                .get_chat(&msg.chat_mid)?
                .is_some_and(|c| c.chat_type == ChatType::User)
        {
            return Ok(None);
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed = tx.execute(
            "INSERT INTO reply_cooldowns(account,chat_mid,last_reply) VALUES(?1,?2,?3)
            ON CONFLICT(account,chat_mid) DO UPDATE SET last_reply=excluded.last_reply
            WHERE last_reply<=?4",
            params![account, msg.chat_mid, now, now - 1_800_000],
        )?;
        if changed == 0 {
            return Ok(None);
        }
        let item = stage(&tx, account, msg.chat_mid.clone(), rule.text.clone(), None)?;
        tx.commit()?;
        Ok(Some(item))
    }
}
