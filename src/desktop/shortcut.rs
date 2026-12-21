use super::{Action, Events};
use anyhow::{Context, Result};
use ashpd::desktop::global_shortcuts::{GlobalShortcuts, NewShortcut};
use futures_util::StreamExt;
use tokio::sync::watch;
use x11rb::{
    connection::Connection,
    protocol::{
        xproto::{ConnectionExt, GrabMode, ModMask},
        Event,
    },
};

const ID: &str = "show-line-nux";
pub(super) async fn run(events: Events, x11: bool, mut enabled: watch::Receiver<bool>) {
    loop {
        if enabled.has_changed().is_err() {
            break;
        }
        if *enabled.borrow_and_update() {
            let result = if x11 {
                tokio::select! {
                    res=listen_x11(&events)=>res,
                    _=enabled.changed()=>continue,
                }
            } else {
                listen_portal(&events, &mut enabled).await
            };
            if let Err(e) = result {
                tracing::warn!("Global shortcut unavailable: {e:#}");
                events.send(Action::Shortcut(
                    "ลงทะเบียนไม่ได้ ตรวจสอบคีย์ที่ถูกใช้งานหรือการรองรับของเดสก์ท็อป".into(),
                ));
            } else {
                continue;
            }
        }
        if enabled.changed().await.is_err() {
            break;
        }
    }
}

async fn listen_portal(events: &Events, enabled: &mut watch::Receiver<bool>) -> Result<()> {
    let portal = GlobalShortcuts::new().await?;
    let session = portal.create_session().await?;
    let listen = async {
        let mut activated = portal.receive_activated().await?;
        let mut closed = session.receive_closed().await?;
        let existing = portal.list_shortcuts(&session).await?.response()?;
        let binding = if let Some(s) = existing.shortcuts().iter().find(|s| s.id() == ID) {
            s.trigger_description().to_owned()
        } else {
            let shortcut = NewShortcut::new(ID, "เปิด LINE_NUX").preferred_trigger("CTRL+ALT+n");
            let bound = portal
                .bind_shortcuts(&session, &[shortcut], None)
                .await?
                .response()?;
            bound
                .shortcuts()
                .iter()
                .find(|s| s.id() == ID)
                .context("shortcut not granted")?
                .trigger_description()
                .to_owned()
        };
        anyhow::ensure!(!binding.is_empty(), "shortcut not assigned");
        events.send(Action::Shortcut(format!("พร้อมใช้ · {binding}")));
        loop {
            tokio::select! {
                signal=activated.next()=>match signal {
                    Some(action) if action.shortcut_id()==ID=>events.send(Action::Show),
                    Some(_)=>{},
                    None=>anyhow::bail!("shortcut stream closed"),
                },
                _=closed.next()=>anyhow::bail!("shortcut session closed"),
            }
        }
    };
    let result = tokio::select! {
        r=listen=>r,
        _=enabled.changed()=>Ok(()),
    };
    let _ = session.close().await;
    result
}

async fn listen_x11(events: &Events) -> Result<()> {
    let conn = tokio::task::spawn_blocking(|| -> Result<_> {
        let (conn, screen) = x11rb::connect(None)?;
        let setup = conn.setup();
        let root = setup.roots[screen].root;
        let first = setup.min_keycode;
        let map = conn
            .get_keyboard_mapping(first, setup.max_keycode - first + 1)?
            .reply()?;
        let col = usize::from(map.keysyms_per_keycode).max(1);
        let idx = map
            .keysyms
            .chunks(col)
            .position(|row| row.contains(&u32::from(b'n')))
            .context("N key not mapped")?;
        let key = first + idx as u8;
        let mods = ModMask::CONTROL | ModMask::M1;
        for mask in [
            mods,
            mods | ModMask::LOCK,
            mods | ModMask::M2,
            mods | ModMask::M2 | ModMask::LOCK,
        ] {
            conn.grab_key(false, root, mask, key, GrabMode::ASYNC, GrabMode::ASYNC)?
                .check()?;
        }
        Ok(conn)
    })
    .await??;
    events.send(Action::Shortcut("พร้อมใช้ · Ctrl+Alt+N".into()));
    loop {
        while let Some(event) = conn.poll_for_event()? {
            if matches!(event, Event::KeyPress(_)) {
                events.send(Action::Show);
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
}
