use futures_util::StreamExt;
use std::collections::VecDeque;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use ashpd::desktop::notification::{Category, Notification, NotificationProxy, Priority};
use ashpd::desktop::Icon;
use tokio::sync::Semaphore;
use tracing::{debug, warn};

use crate::domain::{ChatMessage, DesktopNotificationConfig};

const MAX_NOTIFICATION_BODY_CHARS: usize = 140;
const NOTIFY_SEND_MAX_CONCURRENT: usize = 2;
const NOTIFY_SEND_TIMEOUT: Duration = Duration::from_secs(5);
const PORTAL_RETRY_INITIAL: Duration = Duration::from_secs(2);
const PORTAL_RETRY_MAX: Duration = Duration::from_secs(30);
static NOTIFY_SEQ: AtomicU64 = AtomicU64::new(1);

fn notify_send_semaphore() -> &'static Semaphore {
    static SEM: OnceLock<Semaphore> = OnceLock::new();
    SEM.get_or_init(|| Semaphore::new(NOTIFY_SEND_MAX_CONCURRENT))
}

/// Escape Pango/libnotify markup characters in a notification body passed to `notify-send`.
pub fn escape_notification_markup(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
    out
}

fn wait_child_with_timeout(child: &mut std::process::Child, timeout: Duration) -> Result<std::process::ExitStatus> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait().context("failed to poll notify-send")? {
            return Ok(status);
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!("notify-send timed out after {}s", timeout.as_secs());
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// Determine whether an incoming message should trigger a Linux OS desktop notification.
pub fn should_send_desktop_notification(
    cfg: DesktopNotificationConfig,
    msg: &ChatMessage,
    active_chat_mid: Option<&str>,
    window_focused: bool,
    existed_before: bool,
    chat_muted: bool,
) -> bool {
    if !cfg.enabled || msg.is_outgoing || msg.is_unsent || existed_before || chat_muted {
        return false;
    }
    if window_focused && cfg.mute_active_chat && active_chat_mid == Some(msg.chat_mid.as_str()) {
        return false;
    }
    true
}

/// Format `(title, body)` for a desktop notification, optionally hiding message preview text
/// and truncating long bodies cleanly to 140 Unicode characters with `"…"`.
pub fn format_notification_payload(
    chat_name: Option<&str>,
    msg: &ChatMessage,
    hide_preview: bool,
) -> (String, String) {
    let title = chat_name
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            msg.sender_name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("LINE_NUX")
        .to_string();

    if hide_preview {
        return (title, "มีข้อความใหม่".to_string());
    }

    let raw_preview = msg
        .content
        .preview_text()
        .replace(['\r', '\n'], " ")
        .trim()
        .to_string();
    let preview = if raw_preview.is_empty() {
        "มีข้อความใหม่".to_string()
    } else {
        raw_preview
    };

    let sender = msg
        .sender_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let combined = match sender {
        Some(s) if s != title => format!("{s}: {preview}"),
        _ => preview,
    };

    (
        title,
        truncate_chars(&combined, MAX_NOTIFICATION_BODY_CHARS),
    )
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let total = text.chars().count();
    if total <= max_chars {
        return text.to_string();
    }
    let prefix: String = text.chars().take(max_chars.saturating_sub(1)).collect();
    format!("{prefix}…")
}

/// Send a Linux OS desktop notification via XDG Desktop Portal (`ashpd`), falling back to
/// `notify-send` when the portal is unavailable.
pub async fn send_desktop_notification(
    title: &str,
    body: &str,
    icon_path: Option<&Path>,
) -> Result<()> {
    deliver(title, body, icon_path, None).await
}

fn notification_id() -> String {
    let seq = NOTIFY_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("line-nux-{}-{seq}", std::process::id())
}

async fn deliver(
    title: &str,
    body: &str,
    icon_path: Option<&Path>,
    target: Option<&str>,
) -> Result<()> {
    let portal_res = send_via_portal(title, body, icon_path, target).await;
    if portal_res.is_ok() {
        return Ok(());
    }
    if let Err(portal_err) = &portal_res {
        debug!("XDG Notification portal failed, falling back to notify-send: {portal_err}");
    }

    let _permit = notify_send_semaphore()
        .try_acquire()
        .context("notify-send concurrency limit reached")?;

    let title_owned = title.to_string();
    let body_owned = escape_notification_markup(body);
    let icon_owned = icon_path.map(Path::to_path_buf);

    tokio::task::spawn_blocking(move || {
        let icon_arg = icon_owned
            .as_deref()
            .filter(|p| crate::media::is_non_empty_file(p))
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| "line-nux".to_string());

        let mut child = Command::new("notify-send")
            .args([
                "--app-name=LINE_NUX",
                "--category=im.received",
                &format!("--icon={icon_arg}"),
                "--",
                &title_owned,
                &body_owned,
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .context("failed to execute notify-send")?;

        let status = wait_child_with_timeout(&mut child, NOTIFY_SEND_TIMEOUT)?;
        if !status.success() {
            bail!("notify-send exited with status {status}");
        }
        Ok(())
    })
    .await
    .context("notify-send task panicked")?
}

async fn send_via_portal(
    title: &str,
    body: &str,
    icon_path: Option<&Path>,
    target: Option<&str>,
) -> Result<()> {
    let proxy = NotificationProxy::new()
        .await
        .context("failed to connect to XDG Notification portal")?;
    let id = target.map(str::to_owned).unwrap_or_else(notification_id);

    let mut notification = Notification::new(title)
        .body(body)
        .category(Category::ImMessage)
        .priority(Priority::Normal);

    if target.is_some() {
        notification = notification.default_action("open-chat");
    }
    let icon = icon_path
        .and_then(|p| std::fs::read(p).ok())
        .filter(|bytes| !bytes.is_empty())
        .map(Icon::Bytes)
        .unwrap_or_else(|| Icon::with_names(["line-nux", "mail-unread"]));
    notification = notification.icon(icon);

    proxy
        .add_notification(&id, notification)
        .await
        .context("XDG Notification portal add_notification failed")?;
    Ok(())
}

/// Non-blocking Linux OS desktop notification dispatcher.
#[derive(Debug, Default)]
pub struct DesktopNotifier {
    targets: Mutex<VecDeque<(String, String)>>,
}

impl DesktopNotifier {
    pub fn new() -> Self {
        Self::default()
    }

    fn register(&self, mid: &str) -> String {
        let id = notification_id();
        let mut queue = self.targets.lock().unwrap_or_else(|e| e.into_inner());
        if queue.len() >= 128 {
            queue.pop_front();
        }
        queue.push_back((id.clone(), mid.to_owned()));
        id
    }

    fn take_target(&self, id: &str) -> Option<String> {
        let mut queue = self.targets.lock().unwrap_or_else(|e| e.into_inner());
        let index = queue.iter().position(|(key, _)| key == id)?;
        queue.remove(index).map(|(_, mid)| mid)
    }

    pub fn clear(&self) {
        self.targets
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    pub async fn listen(&self, open: impl Fn(String)) -> Result<()> {
        let mut backoff = PORTAL_RETRY_INITIAL;
        loop {
            match NotificationProxy::new().await {
                Ok(proxy) => match proxy.receive_action_invoked().await {
                    Ok(mut actions) => {
                        backoff = PORTAL_RETRY_INITIAL;
                        while let Some(action) = actions.next().await {
                            if action.name() == "open-chat" {
                                if let Some(mid) = self.take_target(action.id()) {
                                    open(mid);
                                }
                            }
                        }
                        debug!("Notification portal action stream ended; reconnecting");
                    }
                    Err(err) => {
                        warn!("Failed to subscribe to notification actions: {err}; retrying");
                    }
                },
                Err(err) => {
                    debug!("Notification portal unavailable: {err}; retrying");
                }
            }
            tokio::time::sleep(backoff).await;
            backoff = (backoff * 2).min(PORTAL_RETRY_MAX);
        }
    }

    pub fn notify_reminder(&self, mid: &str, count: usize) {
        let id = self.register(mid);
        tokio::spawn(async move {
            if let Err(err) = deliver(
                "LINE_NUX",
                &format!("ถึงเวลาเตือน {count} รายการ"),
                None,
                Some(&id),
            )
            .await
            {
                debug!("Reminder notification failed: {err}");
            }
        });
    }

    #[allow(clippy::too_many_arguments)]
    pub fn notify_incoming(
        &self,
        cfg: DesktopNotificationConfig,
        chat_name: Option<String>,
        msg: &ChatMessage,
        active_chat_mid: Option<&str>,
        window_focused: bool,
        existed_before: bool,
        chat_muted: bool,
    ) {
        if !should_send_desktop_notification(
            cfg,
            msg,
            active_chat_mid,
            window_focused,
            existed_before,
            chat_muted,
        ) {
            return;
        }
        let (title, body) =
            format_notification_payload(chat_name.as_deref(), msg, cfg.hide_preview);
        let id = self.register(&msg.chat_mid);
        tokio::spawn(async move {
            if let Err(err) = deliver(&title, &body, None, Some(&id)).await {
                debug!("Desktop notification dispatch failed: {err:#}");
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::MessageContent;

    #[test]
    fn notification_targets_are_bounded_single_use_and_cleared_on_logout() {
        let notifier = DesktopNotifier::new();
        let first = notifier.register("first");
        for _ in 0..128 {
            notifier.register("other");
        }
        assert_eq!(notifier.take_target(&first), None);
        let id = notifier.register("room");
        assert_eq!(notifier.take_target(&id).as_deref(), Some("room"));
        assert_eq!(notifier.take_target(&id), None);
        let id = notifier.register("room");
        notifier.clear();
        assert_eq!(notifier.take_target(&id), None);
    }

    fn sample_msg(chat_mid: &str, sender: Option<&str>, text: &str) -> ChatMessage {
        ChatMessage {
            id: "m_1".to_string(),
            chat_mid: chat_mid.to_string(),
            sender_mid: "u_sender".to_string(),
            sender_name: sender.map(str::to_string),
            is_outgoing: false,
            content: MessageContent::Text(text.to_string()),
            created_at: 1000,
            is_e2ee: true,
            reply_to_message_id: None,
            is_unsent: false,
            reactions: Vec::new(),
        }
    }

    #[test]
    fn should_send_desktop_notification_covers_all_guard_conditions() {
        let cfg = DesktopNotificationConfig::default();
        let msg = sample_msg("u_mint", Some("น้องมิ้นท์"), "สวัสดีครับ");

        // Disabled globally -> false
        let disabled = DesktopNotificationConfig {
            enabled: false,
            ..cfg
        };
        assert!(!should_send_desktop_notification(
            disabled, &msg, None, false, false, false
        ));

        // Outgoing -> false
        let mut outgoing = msg.clone();
        outgoing.is_outgoing = true;
        assert!(!should_send_desktop_notification(
            cfg, &outgoing, None, false, false, false
        ));

        // Unsent -> false
        let mut unsent = msg.clone();
        unsent.is_unsent = true;
        assert!(!should_send_desktop_notification(
            cfg, &unsent, None, false, false, false
        ));

        // Duplicate (existed_before) -> false
        assert!(!should_send_desktop_notification(
            cfg, &msg, None, false, true, false
        ));

        // Muted chat -> false
        assert!(!should_send_desktop_notification(
            cfg, &msg, None, false, false, true
        ));

        // Focused + active chat + mute_active_chat -> false
        assert!(!should_send_desktop_notification(
            cfg,
            &msg,
            Some("u_mint"),
            true,
            false,
            false
        ));

        // Unfocused + active chat -> true (window is in background!)
        assert!(should_send_desktop_notification(
            cfg,
            &msg,
            Some("u_mint"),
            false,
            false,
            false
        ));

        // Focused + different chat -> true
        assert!(should_send_desktop_notification(
            cfg,
            &msg,
            Some("u_alice"),
            true,
            false,
            false
        ));

        // Focused + active chat with mute_active_chat=false -> true
        let allow_active = DesktopNotificationConfig {
            mute_active_chat: false,
            ..cfg
        };
        assert!(should_send_desktop_notification(
            allow_active,
            &msg,
            Some("u_mint"),
            true,
            false,
            false
        ));
    }

    #[test]
    fn format_notification_payload_handles_user_group_hide_preview_and_thai_truncation() {
        // 1:1 chat: sender equals chat name -> no redundant prefix
        let dm = sample_msg("u_mint", Some("น้องมิ้นท์"), "ไปกินกาแฟกันไหม");
        assert_eq!(
            format_notification_payload(Some("น้องมิ้นท์"), &dm, false),
            ("น้องมิ้นท์".to_string(), "ไปกินกาแฟกันไหม".to_string())
        );

        // Group chat: sender differs from chat name -> "{sender}: {preview}"
        let group = sample_msg("c_rust", Some("สมชาย"), "ปล่อย v0.2.0 แล้วครับ!");
        assert_eq!(
            format_notification_payload(Some("กลุ่ม Rust Thailand"), &group, false),
            (
                "กลุ่ม Rust Thailand".to_string(),
                "สมชาย: ปล่อย v0.2.0 แล้วครับ!".to_string()
            )
        );

        // Hide preview privacy mode
        assert_eq!(
            format_notification_payload(Some("น้องมิ้นท์"), &dm, true),
            ("น้องมิ้นท์".to_string(), "มีข้อความใหม่".to_string())
        );

        // Missing chat name falls back to sender_name, then LINE_NUX
        let anon = sample_msg("u_x", None, "hello");
        assert_eq!(
            format_notification_payload(None, &anon, false),
            ("LINE_NUX".to_string(), "hello".to_string())
        );

        // Long Thai text safely truncates on Unicode char boundary to <= 140 chars ending with "…"
        let long_thai = "ก".repeat(200);
        let long_msg = sample_msg("u_mint", Some("น้องมิ้นท์"), &long_thai);
        let (_, body) = format_notification_payload(Some("น้องมิ้นท์"), &long_msg, false);
        assert_eq!(body.chars().count(), MAX_NOTIFICATION_BODY_CHARS);
        assert!(body.ends_with('…'));
    }

    #[test]
    fn escape_notification_markup_escapes_xml_special_chars() {
        assert_eq!(
            escape_notification_markup("a & b <script>alert(\"x\")</script> > c"),
            "a &amp; b &lt;script&gt;alert(\"x\")&lt;/script&gt; &gt; c"
        );
        assert_eq!(escape_notification_markup("สวัสดี ครับ"), "สวัสดี ครับ");
    }
}
