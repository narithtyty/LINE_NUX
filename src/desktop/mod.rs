//! Linux desktop services communicate with the viewport on the UI thread.
mod autostart;
mod shortcut;
mod tray;

use crate::ui::settings::UiSettings;
use egui::{Context, ViewportCommand as Command};
use std::sync::mpsc;
use tokio::sync::watch;

#[derive(Debug)]
enum Action {
    Chat(String),
    Show,
    Hide,
    Quit,
    Tray(bool),
    Shortcut(String),
}

#[derive(Clone)]
struct Events {
    tx: mpsc::Sender<Action>,
    ctx: Context,
}
impl Events {
    fn send(&self, action: Action) {
        if self.tx.send(action).is_ok() {
            self.ctx.request_repaint();
        }
    }
}

#[derive(Default, Debug, Clone)]
pub struct Status {
    pub tray: bool,
    pub x11: bool,
    pub shortcut: String,
}

pub struct Desktop {
    events: mpsc::Receiver<Action>,
    counts: watch::Sender<u32>,
    shortcuts: watch::Sender<bool>,
    pub status: Status,
    pub hidden: bool,
    quitting: bool,
    was_minimized: bool,
    mock: bool,
    autostart: bool,
}

impl Desktop {
    pub fn start(
        cc: &eframe::CreationContext<'_>,
        rt: &tokio::runtime::Handle,
        mock: bool,
        notifier: std::sync::Arc<crate::media::notify::DesktopNotifier>,
    ) -> Self {
        use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
        let x11 = matches!(
            cc.window_handle().map(|h| h.as_raw()),
            Ok(RawWindowHandle::Xlib(_) | RawWindowHandle::Xcb(_))
        );
        let (tx, rx) = mpsc::channel();
        let events = Events {
            tx,
            ctx: cc.egui_ctx.clone(),
        };
        let notifications = events.clone();
        rt.spawn(async move {
            if let Err(err) = notifier
                .listen(|mid| notifications.send(Action::Chat(mid)))
                .await
            {
                tracing::debug!("Notification actions unavailable: {err}");
            }
        });
        let (counts, count_rx) = watch::channel(0);
        rt.spawn(tray::run(events.clone(), mock, x11, count_rx));
        let (shortcuts, shortcut_rx) = watch::channel(false);
        // XWayland grabs only see X clients. Use the portal for the entire Wayland session.
        let native_x11 = x11 && std::env::var_os("WAYLAND_DISPLAY").is_none();
        rt.spawn(shortcut::run(events, native_x11, shortcut_rx));
        Self {
            events: rx,
            counts,
            shortcuts,
            status: Status {
                x11,
                ..Default::default()
            },
            hidden: false,
            quitting: false,
            was_minimized: false,
            mock,
            autostart: !mock && autostart::enabled(),
        }
    }

    pub fn autostart(&self) -> bool {
        self.autostart
    }

    pub fn configure(&mut self, settings: &mut UiSettings) -> anyhow::Result<()> {
        if self.shortcuts.send_if_modified(|value| {
            let changed = *value != settings.global_shortcut;
            *value = settings.global_shortcut;
            changed
        }) {
            self.status.shortcut = if settings.global_shortcut {
                "กำลังลงทะเบียน…".into()
            } else {
                String::new()
            };
        }
        if !self.mock && self.autostart != settings.autostart {
            if let Err(err) = autostart::set(settings.autostart) {
                settings.autostart = self.autostart;
                return Err(err);
            }
            self.autostart = settings.autostart;
        }
        Ok(())
    }

    pub fn show(&mut self, ctx: &Context) {
        self.hidden = false;
        self.was_minimized = true;
        ctx.send_viewport_cmd(Command::Visible(true));
        ctx.send_viewport_cmd(Command::Minimized(false));
        ctx.send_viewport_cmd(Command::Focus);
        if !self.status.x11 {
            ctx.send_viewport_cmd(Command::RequestUserAttention(
                egui::UserAttentionType::Informational,
            ));
        }
    }

    fn hide(&mut self, ctx: &Context) {
        if self.status.tray && self.status.x11 && !self.quitting {
            self.hidden = true;
            ctx.send_viewport_cmd(Command::Visible(false));
        }
    }

    pub(crate) fn set_badge(&self, badge: u32) {
        self.counts.send_if_modified(|n| {
            let changed = *n != badge;
            *n = badge;
            changed
        });
    }

    pub fn update(&mut self, ctx: &Context, settings: &UiSettings, unread: u32) -> Option<String> {
        let mut target = None;
        self.set_badge(if settings.tray_badge { unread } else { 0 });
        while let Ok(action) = self.events.try_recv() {
            match action {
                Action::Tray(ready) => {
                    self.status.tray = ready;
                    if !ready && self.hidden {
                        self.show(ctx);
                    }
                }
                Action::Shortcut(status) => self.status.shortcut = status,
                Action::Chat(mid) => {
                    self.show(ctx);
                    target = Some(mid);
                }
                Action::Show => self.show(ctx),
                Action::Hide => self.hide(ctx),
                Action::Quit => {
                    self.quitting = true;
                    ctx.send_viewport_cmd(Command::Close);
                }
            }
        }
        let (close, minimized) = ctx.input(|i| {
            (
                i.viewport().close_requested(),
                i.viewport().minimized.unwrap_or(false),
            )
        });
        if self.status.tray && self.status.x11 && !self.quitting {
            if close && settings.close_to_tray {
                ctx.send_viewport_cmd(Command::CancelClose);
                self.hide(ctx);
            } else if minimized && !self.was_minimized && settings.minimize_to_tray {
                self.hide(ctx);
            }
        }
        self.was_minimized = minimized;
        target
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn desktop(x11: bool) -> (Desktop, mpsc::Sender<Action>) {
        let (tx, events) = mpsc::channel();
        let (counts, _) = watch::channel(0);
        let (shortcuts, _) = watch::channel(false);
        (
            Desktop {
                events,
                counts,
                shortcuts,
                status: Status {
                    x11,
                    ..Default::default()
                },
                hidden: false,
                quitting: false,
                was_minimized: false,
                mock: true,
                autostart: false,
            },
            tx,
        )
    }
    fn frame(app: &mut Desktop, close: bool, minimized: bool) -> Vec<Command> {
        let mut input = egui::RawInput::default();
        let view = input.viewports.get_mut(&egui::ViewportId::ROOT).unwrap();
        if close {
            view.events.push(egui::ViewportEvent::Close);
        }
        view.minimized = Some(minimized);
        let settings = UiSettings {
            close_to_tray: true,
            minimize_to_tray: true,
            ..Default::default()
        };
        let output = Context::default().run(input, |ctx| {
            app.update(ctx, &settings, 12);
        });
        output.viewport_output[&egui::ViewportId::ROOT]
            .commands
            .clone()
    }
    #[test]
    fn close_interception_requires_recoverable_tray_and_respects_quit() {
        let (mut app, tx) = desktop(true);
        assert!(!frame(&mut app, true, false).contains(&Command::CancelClose));
        tx.send(Action::Tray(true)).unwrap();
        let cmds = frame(&mut app, true, false);
        assert!(cmds.contains(&Command::CancelClose) && cmds.contains(&Command::Visible(false)));
        assert!(app.hidden);
        tx.send(Action::Tray(false)).unwrap();
        assert!(frame(&mut app, false, false).contains(&Command::Visible(true)));
        assert!(!app.hidden);
        tx.send(Action::Tray(true)).unwrap();
        tx.send(Action::Quit).unwrap();
        let cmds = frame(&mut app, true, false);
        assert!(cmds.contains(&Command::Close) && !cmds.contains(&Command::CancelClose));
    }

    #[test]
    fn minimize_then_restore_and_native_wayland_fallback() {
        for x11 in [true, false] {
            let (mut app, tx) = desktop(x11);
            tx.send(Action::Tray(true)).unwrap();
            let cmds = frame(&mut app, false, true);
            assert_eq!(cmds.contains(&Command::Visible(false)), x11);
            assert_eq!(app.hidden, x11);
            tx.send(Action::Show).unwrap();
            let cmds = frame(&mut app, false, true);
            assert!(cmds.contains(&Command::Focus) && !app.hidden);
            assert_eq!(
                frame(&mut app, true, false).contains(&Command::CancelClose),
                x11
            );
        }
    }
}
