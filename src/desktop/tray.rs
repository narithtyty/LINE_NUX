use super::{Action, Events};
use image::{Rgba, RgbaImage};
use ksni::{menu::StandardItem, Icon, MenuItem, ToolTip, Tray, TrayMethods};
use tokio::sync::watch;

struct AppTray {
    events: Events,
    mock: bool,
    can_hide: bool,
    unread: u32,
    icon: Icon,
}

impl Tray for AppTray {
    fn id(&self) -> String {
        if self.mock {
            "line-nux-mock"
        } else {
            "line-nux"
        }
        .into()
    }
    fn title(&self) -> String {
        let name = if self.mock {
            "LINE_NUX (Mock)"
        } else {
            "LINE_NUX"
        };
        format!("{name} · ยังไม่อ่าน {}", self.unread)
    }
    fn tool_tip(&self) -> ToolTip {
        ToolTip {
            title: self.title(),
            ..Default::default()
        }
    }
    fn icon_pixmap(&self) -> Vec<Icon> {
        vec![self.icon.clone()]
    }
    fn activate(&mut self, _: i32, _: i32) {
        self.events.send(Action::Show);
    }
    fn watcher_offline(&self, _: ksni::OfflineReason) -> bool {
        self.events.send(Action::Tray(false));
        true
    }
    fn watcher_online(&self) {
        self.events.send(Action::Tray(true));
    }
    fn menu(&self) -> Vec<MenuItem<Self>> {
        let mut items = vec![StandardItem {
            label: format!("เปิด LINE_NUX ({})", self.unread),
            activate: Box::new(|tray: &mut Self| tray.events.send(Action::Show)),
            ..Default::default()
        }
        .into()];
        if self.can_hide {
            items.push(
                StandardItem {
                    label: "ซ่อนลงถาดระบบ".into(),
                    activate: Box::new(|tray: &mut Self| tray.events.send(Action::Hide)),
                    ..Default::default()
                }
                .into(),
            );
        }
        items.push(MenuItem::Separator);
        items.push(
            StandardItem {
                label: "ออกจากโปรแกรม".into(),
                icon_name: "application-exit".into(),
                activate: Box::new(|tray: &mut Self| tray.events.send(Action::Quit)),
                ..Default::default()
            }
            .into(),
        );
        items
    }
}

// Three columns of five bits per glyph keep the count legible without a font dependency.
const GLYPHS: [[u8; 5]; 11] = [
    [7, 5, 5, 5, 7],
    [2, 6, 2, 2, 7],
    [7, 1, 7, 4, 7],
    [7, 1, 7, 1, 7],
    [5, 5, 7, 1, 1],
    [7, 4, 7, 1, 7],
    [7, 4, 7, 5, 7],
    [7, 1, 2, 2, 2],
    [7, 5, 7, 5, 7],
    [7, 5, 7, 1, 7],
    [0, 2, 7, 2, 0],
];

fn badge(base: &RgbaImage, unread: u32) -> Icon {
    let mut img = base.clone();
    if unread > 0 {
        let text = if unread > 99 {
            "99+".into()
        } else {
            unread.to_string()
        };
        let scale = if text.len() == 3 { 4 } else { 5 };
        let width = (text.len() as u32 * 4 - 1) * scale;
        let left = 64 - (width + 10).max(34);
        let height = 5 * scale + 8;
        for y in 0..height {
            for x in left..64 {
                let dx = x.abs_diff(x.clamp(left + 9, 54));
                let dy = y.abs_diff(y.clamp(9, height - 10));
                if dx * dx + dy * dy <= 81 {
                    img.put_pixel(x, y, Rgba([215, 26, 52, 255]));
                }
            }
        }
        for (i, ch) in text.chars().enumerate() {
            let glyph = GLYPHS[ch.to_digit(10).unwrap_or(10) as usize];
            let start = (left + 64 - width) / 2 + i as u32 * 4 * scale;
            for y in 0..5 * scale {
                for x in 0..3 * scale {
                    if glyph[(y / scale) as usize] & (4 >> (x / scale)) != 0 {
                        img.put_pixel(start + x, 4 + y, Rgba([255; 4]));
                    }
                }
            }
        }
    }
    let mut data = img.into_raw();
    for pixel in data.as_chunks_mut::<4>().0 {
        pixel.rotate_right(1);
    }
    Icon {
        width: 64,
        height: 64,
        data,
    }
}

pub(super) async fn run(
    events: Events,
    mock: bool,
    can_hide: bool,
    mut counts: watch::Receiver<u32>,
) {
    let base = image::load_from_memory(include_bytes!("../../packaging/line-nux.png"))
        .expect("bundled tray icon")
        .resize_exact(64, 64, image::imageops::FilterType::Lanczos3)
        .to_rgba8();
    loop {
        let unread = *counts.borrow_and_update();
        let tray = AppTray {
            events: events.clone(),
            mock,
            can_hide,
            unread,
            icon: badge(&base, unread),
        };
        match tray.spawn().await {
            Ok(handle) => {
                events.send(Action::Tray(true));
                loop {
                    tokio::select! {
                        change=counts.changed() => {
                            if change.is_err() { handle.shutdown().await; return; }
                            let count=*counts.borrow_and_update();
                            let icon=badge(&base,count);
                            if handle.update(move |tray| {tray.unread=count; tray.icon=icon;}).await.is_none() { break; }
                        }
                        _=tokio::time::sleep(std::time::Duration::from_secs(3)) => {
                            if handle.is_closed() { break; }
                        }
                    }
                }
            }
            Err(err) => tracing::debug!("Tray unavailable: {err}"),
        }
        events.send(Action::Tray(false));
        // Autostart may run before the panel and its watcher are ready.
        tokio::time::sleep(std::time::Duration::from_secs(15)).await;
        if counts.has_changed().is_err() {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn tray_badges_have_argb_pixels_and_cap_at_99_plus() {
        let img = RgbaImage::from_pixel(64, 64, Rgba([1, 2, 3, 4]));
        let plain = badge(&img, 0);
        assert_eq!(&plain.data[..4], &[4, 1, 2, 3]);
        assert_eq!(plain.data.len(), 64 * 64 * 4);
        assert_ne!(plain.data, badge(&img, 1).data);
        assert_ne!(badge(&img, 9).data, badge(&img, 99).data);
        assert_ne!(badge(&img, 99).data, badge(&img, 100).data);
        assert_eq!(badge(&img, 100).data, badge(&img, u32::MAX).data);
    }
}

#[cfg(test)]
mod dbus_tests {
    use super::*;
    // Run only in a fresh dbus-run-session, never register a watcher on a user's desktop.
    struct Watcher(tokio::sync::mpsc::UnboundedSender<String>);
    #[zbus::interface(name = "org.kde.StatusNotifierWatcher")]
    impl Watcher {
        fn register_status_notifier_item(&self, service: &str) {
            let _ = self.0.send(service.to_owned());
        }
        #[zbus(property)]
        fn is_status_notifier_host_registered(&self) -> bool {
            true
        }
    }

    #[tokio::test]
    #[ignore = "requires dbus-run-session and permission to bind a private session socket"]
    async fn tray_dbus_roundtrip() -> anyhow::Result<()> {
        if std::env::var_os("LINE_NUX_ISOLATED_TRAY_TEST").is_none() {
            let result = std::process::Command::new("dbus-run-session")
                .args(["--"])
                .arg(std::env::current_exe()?)
                .args([
                    "--ignored",
                    "--exact",
                    "desktop::tray::dbus_tests::tray_dbus_roundtrip",
                ])
                .env("LINE_NUX_ISOLATED_TRAY_TEST", "1")
                .output();
            let output = result?;
            assert!(
                output.status.success(),
                "{} {}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return Ok(());
        }
        tokio::time::timeout(std::time::Duration::from_secs(8), async {
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            let bus = zbus::connection::Builder::session()?
                .name("org.kde.StatusNotifierWatcher")?
                .serve_at("/StatusNotifierWatcher", Watcher(tx))?
                .build()
                .await?;
            let (tx, events) = std::sync::mpsc::channel();
            let (counts, receiver) = watch::channel(0);
            let task = tokio::spawn(run(
                Events {
                    tx,
                    ctx: egui::Context::default(),
                },
                true,
                true,
                receiver,
            ));
            let name = rx.recv().await.unwrap();
            let proxy = zbus::Proxy::new(
                &bus,
                name.as_str(),
                "/StatusNotifierItem",
                "org.kde.StatusNotifierItem",
            )
            .await?;
            loop {
                if matches!(events.try_recv(), Ok(Action::Tray(true))) {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            counts.send(42)?;
            loop {
                let value = bus
                    .call_method(
                        Some(name.as_str()),
                        "/StatusNotifierItem",
                        Some("org.freedesktop.DBus.Properties"),
                        "Get",
                        &("org.kde.StatusNotifierItem", "Title"),
                    )
                    .await?;
                let title: String = value
                    .body()
                    .deserialize::<zbus::zvariant::OwnedValue>()?
                    .try_into()?;
                if title.ends_with("42") {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            let _: () = proxy.call("Activate", &(0i32, 0i32)).await?;
            assert!(matches!(events.try_recv(), Ok(Action::Show)));
            drop(counts);
            task.await?;
            Ok::<_, anyhow::Error>(())
        })
        .await?
    }
}
