pub mod bridge;
pub mod config;
#[cfg(target_os = "linux")]
pub mod desktop;
#[cfg(not(target_os = "linux"))]
pub mod desktop {
    //! Minimal desktop-integration shim for macOS.
    use crate::ui::settings::UiSettings;
    use egui::Context;

    #[derive(Default, Debug, Clone)]
    pub struct Status {
        pub tray: bool,
        pub x11: bool,
        pub shortcut: String,
    }

    pub struct Desktop {
        pub status: Status,
        pub hidden: bool,
    }

    impl Desktop {
        pub fn start(
            _cc: &eframe::CreationContext<'_>,
            _rt: &tokio::runtime::Handle,
            _mock: bool,
            _notifier: std::sync::Arc<crate::media::notify::DesktopNotifier>,
        ) -> Self {
            Self {
                status: Status::default(),
                hidden: false,
            }
        }

        pub fn autostart(&self) -> bool {
            false
        }

        pub fn configure(&mut self, _settings: &mut UiSettings) -> anyhow::Result<()> {
            Ok(())
        }

        pub fn show(&mut self, ctx: &Context) {
            self.hidden = false;
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        }

        pub fn set_badge(&self, _badge: u32) {}

        pub fn update(
            &mut self,
            _ctx: &Context,
            _settings: &UiSettings,
            _unread: u32,
        ) -> Option<String> {
            None
        }
    }
}
pub mod domain;
pub mod media;
pub mod protocol;
pub mod storage;
pub mod ui;
