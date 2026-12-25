use super::{Action, Events};
use anyhow::{Context, Result};
use ashpd::desktop::global_shortcuts::{GlobalShortcuts, NewShortcut};
use futures_util::StreamExt;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::Duration;
use tokio::sync::watch;
use x11rb::{
    connection::Connection,
    protocol::{
        xproto::{ConnectionExt, GrabMode, ModMask, Window},
        Event,
    },
};

const ID: &str = "show-line-nux";
const PORTAL_RETRY_INITIAL: Duration = Duration::from_secs(2);
const PORTAL_RETRY_MAX: Duration = Duration::from_secs(30);

pub(super) async fn run(events: Events, x11: bool, mut enabled: watch::Receiver<bool>) {
    let mut backoff = PORTAL_RETRY_INITIAL;
    loop {
        if enabled.has_changed().is_err() {
            break;
        }
        if *enabled.borrow_and_update() {
            let result = if x11 {
                listen_x11(&events, &mut enabled).await
            } else {
                listen_portal(&events, &mut enabled).await
            };
            match result {
                Ok(()) => {
                    backoff = PORTAL_RETRY_INITIAL;
                    continue;
                }
                Err(e) => {
                    tracing::warn!("Global shortcut unavailable: {e:#}");
                    events.send(Action::Shortcut(
                        "ลงทะเบียนไม่ได้ ตรวจสอบคีย์ที่ถูกใช้งานหรือการรองรับของเดสก์ท็อป".into(),
                    ));
                    if !x11 {
                        tokio::select! {
                            _ = tokio::time::sleep(backoff) => {
                                backoff = (backoff * 2).min(PORTAL_RETRY_MAX);
                                continue;
                            }
                            res = enabled.changed() => {
                                if res.is_err() {
                                    break;
                                }
                                backoff = PORTAL_RETRY_INITIAL;
                                continue;
                            }
                        }
                    }
                }
            }
        }
        if enabled.changed().await.is_err() {
            break;
        }
    }
}

async fn listen_portal(events: &Events, enabled: &mut watch::Receiver<bool>) -> Result<()> {
    let portal = tokio::select! {
        res = GlobalShortcuts::new() => res?,
        _ = enabled.changed() => return Ok(()),
    };
    let session = tokio::select! {
        res = portal.create_session() => res?,
        _ = enabled.changed() => return Ok(()),
    };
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

fn find_and_grab_n<C: Connection>(conn: &C, root: Window) -> Result<u8> {
    let setup = conn.setup();
    let first = setup.min_keycode;
    let map = conn
        .get_keyboard_mapping(first, setup.max_keycode - first + 1)?
        .reply()?;
    let col = usize::from(map.keysyms_per_keycode).max(1);
    let idx = map
        .keysyms
        .chunks(col)
        .position(|row| matches!(row.first().copied(), Some(k) if k == u32::from(b'n') || k == u32::from(b'N')))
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
    Ok(key)
}

async fn listen_x11(events: &Events, enabled: &mut watch::Receiver<bool>) -> Result<()> {
    let stop = Arc::new(AtomicBool::new(false));
    let stop_worker = Arc::clone(&stop);
    let worker_events = events.clone();

    let mut handle = tokio::task::spawn_blocking(move || -> Result<()> {
        let (conn, screen) = x11rb::connect(None)?;
        let root = conn.setup().roots[screen].root;
        let mut grabbed_key = find_and_grab_n(&conn, root)?;
        worker_events.send(Action::Shortcut("พร้อมใช้ · Ctrl+Alt+N".into()));
        while !stop_worker.load(Ordering::Acquire) {
            while let Some(event) = conn.poll_for_event()? {
                match event {
                    Event::KeyPress(_) => worker_events.send(Action::Show),
                    Event::MappingNotify(_) => {
                        let _ = conn.ungrab_key(grabbed_key, root, ModMask::ANY);
                        if let Ok(next_key) = find_and_grab_n(&conn, root) {
                            grabbed_key = next_key;
                        }
                    }
                    _ => {}
                }
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let _ = conn.ungrab_key(grabbed_key, root, ModMask::ANY);
        let _ = conn.flush();
        Ok(())
    });

    tokio::select! {
        res = &mut handle => {
            res??;
            Ok(())
        }
        _ = enabled.changed() => {
            stop.store(true, Ordering::Release);
            let _ = handle.await;
            Ok(())
        }
    }
}
