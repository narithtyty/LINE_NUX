use super::{now_ms, BackendEvent, WorkerCtx};
use crate::domain::{
    automation::{Change, Preferences, Snapshot},
    ChatMessage,
};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use tracing::warn;

#[derive(Default, Clone)]
pub(super) struct Automation {
    online: Arc<AtomicBool>,
    pending: Arc<AtomicBool>,
    prefs: Arc<Mutex<Preferences>>,
}

impl Automation {
    pub fn online(&self) -> bool {
        self.online.load(Ordering::Relaxed)
    }
    pub fn connected(&self, online: bool) {
        self.online.store(online, Ordering::Relaxed);
    }
    pub fn quiet(&self) -> bool {
        self.prefs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .quiet
            .active()
    }
    pub fn reset(&self) {
        self.connected(false);
        self.pending.store(false, Ordering::Relaxed);
        *self.prefs.lock().unwrap_or_else(|e| e.into_inner()) = Preferences::default();
    }
}

impl WorkerCtx {
    fn publish_automation(&self, snapshot: Snapshot) {
        *self
            .automation
            .prefs
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = snapshot.prefs.clone();
        self.automation
            .pending
            .store(snapshot.jobs.iter().any(|j| !j.fired), Ordering::Relaxed);
        self.emit(BackendEvent::AutomationLoaded(snapshot));
    }

    pub(super) async fn reload_automation(&self, account: String) {
        match self.with_store(move |s| s.automation(&account)).await {
            Ok(snapshot) => self.publish_automation(snapshot),
            Err(err) => self.emit(BackendEvent::ErrorToast(format!("โหลดงานอัตโนมัติไม่ได้ {err}"))),
        }
    }

    pub(super) async fn change_automation(&self, change: Change) {
        let Some(account) = self.my_mid() else {
            return;
        };
        let result = self
            .with_store(move |s| {
                s.change_automation(&account, change, now_ms())?;
                s.automation(&account)
            })
            .await;
        match result {
            Ok(snapshot) => {
                self.publish_automation(snapshot);
                self.emit(BackendEvent::AutomationSaved(Ok(())));
                if !self.concealed.load(Ordering::Acquire) && !self.automation.quiet() {
                    self.run_automation().await;
                }
            }
            Err(err) => self.emit(BackendEvent::AutomationSaved(Err(err.to_string()))),
        }
    }

    pub(super) async fn run_automation(&self) {
        if !self.automation.pending.load(Ordering::Relaxed) {
            return;
        }
        let Some(account) = self.my_mid() else {
            return;
        };
        let owner = account.clone();
        let online = self.automation.online();
        let deliver_reminders =
            !self.concealed.load(Ordering::Acquire) && !self.automation.quiet();
        let due = match self
            .with_store(move |s| s.take_due(&owner, now_ms(), online, deliver_reminders))
            .await
        {
            Ok(Some(due)) => due,
            Ok(None) => return,
            Err(e) => {
                warn!("Failed to claim queued work: {e}");
                return;
            }
        };
        if let Some(item) = due.pending {
            self.send_pending(account.clone(), item);
        }
        self.reload_automation(account).await;
        if !due.reminders.is_empty()
            && !self.concealed.load(Ordering::Acquire)
            && !self.automation.quiet()
        {
            self.emit(BackendEvent::RemindersDue(due.reminders.len()));
            if self
                .desktop_notify_config
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .enabled
            {
                // One desktop alert for a burst of overdue reminders after startup.
                self.desktop_notifier
                    .notify_reminder(&due.reminders[0], due.reminders.len());
            }
        }
    }

    pub(super) async fn reply_if_matched(&self, msg: &ChatMessage) {
        if !self.automation.online() || msg.is_outgoing || msg.is_unsent {
            return;
        }
        let Some(account) = self.my_mid() else {
            return;
        };
        let prefs = {
            let guard = self
                .automation
                .prefs
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if !guard.rules.contains_key(&msg.chat_mid) {
                return;
            }
            guard.clone()
        };
        let owner = account.clone();
        let incoming = msg.clone();
        match self
            .with_store(move |s| s.auto_reply(&owner, &prefs, &incoming, now_ms()))
            .await
        {
            Ok(Some(item)) => self.send_pending(account, item),
            Ok(None) => {}
            Err(err) => self.emit(BackendEvent::ErrorToast(format!("ตอบกลับอัตโนมัติไม่ได้ {err}"))),
        }
    }

    pub(super) async fn queue_offline(
        &self,
        account: String,
        mid: String,
        text: String,
        reply: Option<String>,
    ) {
        let (owner, room, body) = (account.clone(), mid.clone(), text.clone());
        match self
            .with_store(move |s| s.queue_offline(&owner, &room, &body, reply.as_deref(), now_ms()))
            .await
        {
            Ok(()) => {
                self.reload_automation(account).await;
                self.emit(BackendEvent::InfoToast(
                    "บันทึกไว้ในคิว จะส่งเมื่อเชื่อมต่ออีกครั้ง".into(),
                ));
            }
            Err(err) => {
                self.emit(BackendEvent::DraftSaveFailed {
                    chat_mid: mid,
                    text,
                });
                self.emit(BackendEvent::ErrorToast(format!("เก็บข้อความในคิวไม่ได้ {err}")));
            }
        }
    }
}
