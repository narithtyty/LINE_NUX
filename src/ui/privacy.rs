use anyhow::{ensure, Result};
use egui::{Context, Key, Modifiers, Ui};
use ring::{
    pbkdf2,
    rand::{SecureRandom, SystemRandom},
};
use serde::{Deserialize, Serialize};
use std::{
    num::NonZeroU32,
    path::Path,
    sync::mpsc::{self, Receiver},
    time::{Duration, Instant},
};

const COST: NonZeroU32 = NonZeroU32::new(600_000).unwrap();
const FILE: &str = "app-lock-v1.json";
#[derive(Clone, Serialize, Deserialize)]
struct Credential {
    salt: [u8; 16],
    hash: [u8; 32],
    minutes: u32,
}
impl Credential {
    fn new(password: &str, minutes: u32) -> Result<Self> {
        ensure!(
            password.trim().chars().count() >= 8,
            "ใช้รหัสผ่านอย่างน้อย 8 ตัวอักษร"
        );
        let mut salt = [0; 16];
        SystemRandom::new()
            .fill(&mut salt)
            .map_err(|_| anyhow::anyhow!("สร้างค่าสุ่มไม่ได้"))?;
        let mut hash = [0; 32];
        pbkdf2::derive(
            pbkdf2::PBKDF2_HMAC_SHA256,
            COST,
            &salt,
            password.as_bytes(),
            &mut hash,
        );
        Ok(Self {
            salt,
            hash,
            minutes,
        })
    }
    fn matches(&self, password: &str) -> bool {
        pbkdf2::verify(
            pbkdf2::PBKDF2_HMAC_SHA256,
            COST,
            &self.salt,
            password.as_bytes(),
            &self.hash,
        )
        .is_ok()
    }
}

fn is_genuine_activity_event(ev: &egui::Event) -> bool {
    matches!(
        ev,
        egui::Event::PointerMoved(_)
            | egui::Event::PointerButton { .. }
            | egui::Event::MouseWheel { .. }
            | egui::Event::Text(_)
            | egui::Event::Key { .. }
            | egui::Event::Touch { .. }
    )
}

pub struct Privacy {
    credential: Option<Credential>,
    broken: bool,
    locked: bool,
    curtain: bool,
    last_activity: Instant,
    retry: Instant,
    attempts: u32,
    field_epoch: u64,
    minutes: u32,
    current: String,
    new: String,
    confirm: String,
    note: String,
    verify_rx: Option<Receiver<bool>>,
}
impl Privacy {
    pub fn load(dir: &Path) -> Self {
        let mut broken = false;
        let credential = match std::fs::read(dir.join(FILE)) {
            Ok(bytes) => match serde_json::from_slice::<Credential>(&bytes) {
                Ok(c) if matches!(c.minutes, 1 | 5 | 15 | 30) => Some(c),
                _ => {
                    broken = true;
                    None
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(_) => {
                broken = true;
                None
            }
        };
        let now = Instant::now();
        Self {
            broken,
            locked: broken || credential.is_some(),
            curtain: false,
            minutes: credential.as_ref().map_or(5, |c| c.minutes),
            credential,
            last_activity: now,
            retry: now,
            attempts: 0,
            field_epoch: 0,
            current: String::new(),
            new: String::new(),
            confirm: String::new(),
            note: String::new(),
            verify_rx: None,
        }
    }
    pub fn clear_fields(&mut self) {
        self.current.clear();
        self.new.clear();
        self.confirm.clear();
        self.note.clear();
    }
    fn record_failed_attempt(&mut self) {
        self.attempts += 1;
        if self.attempts >= 3 {
            self.retry = Instant::now() + Duration::from_secs(5 << (self.attempts - 3).min(4));
        }
        self.note = "รหัสผ่านไม่ถูกต้อง".into();
    }
    fn authenticate(&mut self) -> Result<()> {
        ensure!(Instant::now() >= self.retry, "โปรดรอก่อนลองอีกครั้ง");
        self.field_epoch += 1;
        let password = std::mem::take(&mut self.current);
        if !self
            .credential
            .as_ref()
            .is_some_and(|c| c.matches(&password))
        {
            self.record_failed_attempt();
            anyhow::bail!("รหัสผ่านไม่ถูกต้อง");
        }
        self.attempts = 0;
        Ok(())
    }
    fn start_async_unlock(&mut self, ctx: &Context) {
        if self.verify_rx.is_some() {
            return;
        }
        if Instant::now() < self.retry {
            self.note = "โปรดรอก่อนลองอีกครั้ง".into();
            return;
        }
        if self.current.is_empty() {
            return;
        }
        let Some(cred) = self.credential.clone() else {
            return;
        };
        self.field_epoch += 1;
        let password = std::mem::take(&mut self.current);
        self.note.clear();
        let (tx, rx) = mpsc::channel();
        let repaint_ctx = ctx.clone();
        std::thread::spawn(move || {
            let ok = cred.matches(&password);
            let _ = tx.send(ok);
            repaint_ctx.request_repaint();
        });
        self.verify_rx = Some(rx);
    }
    fn poll_async_unlock(&mut self, ctx: &Context) {
        let Some(rx) = self.verify_rx.as_ref() else {
            return;
        };
        match rx.try_recv() {
            Ok(true) => {
                self.verify_rx = None;
                self.attempts = 0;
                self.locked = false;
                self.last_activity = Instant::now();
                self.clear_fields();
                ctx.request_repaint();
            }
            Ok(false) => {
                self.verify_rx = None;
                self.record_failed_attempt();
                ctx.request_repaint();
            }
            Err(mpsc::TryRecvError::Empty) => {
                ctx.request_repaint_after(Duration::from_millis(50));
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                self.verify_rx = None;
                self.note = "ตรวจสอบรหัสผ่านไม่สำเร็จ".into();
            }
        }
    }
    fn save(&mut self, dir: &Path, disable: bool) -> Result<()> {
        ensure!(!self.broken, "อ่านไฟล์ล็อกไม่ได้");
        if self.credential.is_some() {
            self.authenticate()?;
        }
        let path = dir.join(FILE);
        if disable {
            std::fs::remove_file(path)?;
            self.credential = None;
        } else {
            ensure!(self.new == self.confirm, "รหัสผ่านใหม่ไม่ตรงกัน");
            let credential =
                if let Some(old) = self.credential.as_ref().filter(|_| self.new.is_empty()) {
                    Credential {
                        salt: old.salt,
                        hash: old.hash,
                        minutes: self.minutes,
                    }
                } else {
                    Credential::new(&self.new, self.minutes)?
                };
            std::fs::create_dir_all(dir)?;
            let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
            serde_json::to_writer(&mut tmp, &credential)?;
            tmp.as_file().sync_all()?;
            tmp.persist(path)?;
            self.credential = Some(credential);
            self.last_activity = Instant::now();
        }
        self.clear_fields();
        self.note = "บันทึกแล้ว".into();
        Ok(())
    }
    fn lock(&mut self) {
        self.clear_fields();
        self.verify_rx = None;
        self.curtain = false;
        self.locked = true;
    }
    pub fn covered(&self) -> bool {
        self.locked || self.curtain
    }
    pub fn update(&mut self, ctx: &Context, hidden: bool) {
        if !self.locked {
            if let Some(c) = &self.credential {
                let limit = Duration::from_secs(u64::from(c.minutes) * 60);
                if hidden
                    || self.last_activity.elapsed() >= limit
                    || ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::L))
                {
                    self.lock();
                    return;
                }
                ctx.request_repaint_after(limit.saturating_sub(self.last_activity.elapsed()));
            }
            if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND | Modifiers::SHIFT, Key::P)) {
                self.curtain = !self.curtain;
                self.clear_fields();
            }
            if ctx.input(|i| i.events.iter().any(is_genuine_activity_event)) {
                self.last_activity = Instant::now();
            }
        }
    }
    fn field(ui: &mut Ui, value: &mut String, label: &str) -> egui::Response {
        ui.add(
            egui::TextEdit::singleline(value)
                .password(true)
                .hint_text(label)
                .char_limit(256),
        )
    }
    fn feedback(&self, ui: &mut Ui) {
        if !self.note.is_empty() {
            ui.label(&self.note);
        }
        let wait = self.retry.saturating_duration_since(Instant::now());
        if !wait.is_zero() {
            ui.label(format!("ลองใหม่ใน {} วินาที", wait.as_secs() + 1));
            ui.ctx().request_repaint_after(Duration::from_secs(1));
        }
    }
    pub fn screen(&mut self, ctx: &Context) {
        self.poll_async_unlock(ctx);
        egui::CentralPanel::default().show(ctx, |ui| {
            ui.add_space(ui.available_height() * 0.3);
            ui.vertical_centered(|ui| {
                ui.heading("LINE_NUX");
                if self.broken {
                    ui.label("อ่านไฟล์ App Lock ไม่ได้ โปรดตรวจสอบสิทธิ์หรือคืนค่าไฟล์จากสำเนาสำรอง");
                } else if self.locked {
                    ui.label("ล็อกแอปอยู่");
                    let verifying = self.verify_rx.is_some();
                    if verifying {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label("กำลังตรวจสอบ...");
                        });
                    } else {
                        let input = ui
                            .push_id(("unlock", self.field_epoch), |ui| {
                                Self::field(ui, &mut self.current, "รหัสผ่านแอป")
                            })
                            .inner;
                        input.request_focus();
                        let submit =
                            ui.button("ปลดล็อก").clicked() || ctx.input(|i| i.key_pressed(Key::Enter));
                        if submit && !self.current.is_empty() {
                            self.start_async_unlock(ctx);
                        }
                    }
                    self.feedback(ui);
                } else {
                    ui.label("โหมดส่วนตัว · Ctrl+Shift+P");
                    if ui.button("กลับไปที่แชต").clicked() {
                        self.curtain = false;
                        ctx.request_repaint();
                    }
                }
            });
        });
    }
    pub fn settings(&mut self, ui: &mut Ui, dir: &Path) {
        ui.strong("โหมดส่วนตัว · Ctrl+Shift+P");
        ui.label("ซ่อนหน้าจอและหยุดแจ้งเตือนชั่วคราว กดซ้ำเพื่อกลับโดยไม่ใช้รหัส");
        if ui.button("ซ่อนหน้าจอ").clicked() {
            self.curtain = true;
            self.clear_fields();
        }
        ui.separator();
        let enabled = self.credential.is_some();
        ui.strong(if enabled {
            "ล็อกแอป · เปิดอยู่ · Ctrl+L"
        } else {
            "ล็อกแอป · ปิดอยู่"
        });
        ui.label("ล็อกเมื่อเปิดแอป ย่อหน้าต่าง หรือไม่มีการใช้งาน ใช้รหัสเดียวทุกบัญชีบนเครื่องนี้");
        ui.label("รหัสนี้ป้องกันการเปิดหน้าจอเท่านั้น ไฟล์ในเครื่องไม่ได้เข้ารหัส");
        if enabled {
            if ui.button("ล็อกทันที").clicked() {
                self.lock();
                return;
            }
            Self::field(ui, &mut self.current, "รหัสผ่านปัจจุบัน");
        }
        Self::field(ui, &mut self.new, "รหัสผ่านใหม่ อย่างน้อย 8 ตัวอักษร");
        Self::field(ui, &mut self.confirm, "ยืนยันรหัสผ่านใหม่");
        ui.horizontal_wrapped(|ui| {
            ui.label("ล็อกเมื่อไม่ได้ใช้งาน (นาที)");
            for n in [1, 5, 15, 30] {
                ui.selectable_value(&mut self.minutes, n, n.to_string());
            }
        });
        if enabled {
            ui.small("เว้นรหัสใหม่ว่างเพื่อเปลี่ยนเฉพาะเวลา");
        }
        ui.horizontal_wrapped(|ui| {
            if ui
                .button(if enabled {
                    "บันทึก"
                } else {
                    "เปิดใช้ App Lock"
                })
                .clicked()
            {
                if let Err(e) = self.save(dir, false) {
                    self.note = e.to_string();
                }
            }
            if enabled && ui.button("ปิด App Lock").clicked() {
                if let Err(e) = self.save(dir, true) {
                    self.note = e.to_string();
                }
            }
        });
        self.feedback(ui);
        ui.separator();
        ui.strong("แยกข้อมูลบัญชี");
        ui.label("แชต คิวงาน และแคชสื่อแยกตามบัญชี การตั้งค่าแอปใช้ร่วมกัน");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn lock_persists_requires_password_and_fails_closed() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();
        let mut p = Privacy::load(dir);
        assert!(!p.covered());
        p.new = "short".into();
        p.confirm = p.new.clone();
        assert!(p.save(dir, false).is_err());
        p.new = "example passphrase".into();
        p.confirm = p.new.clone();
        p.save(dir, false)?;
        let file = dir.join(FILE);
        assert!(!std::fs::read_to_string(&file)?.contains("example passphrase"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&file)?.permissions().mode() & 0o777,
                0o600
            );
        }
        let mut p = Privacy::load(dir);
        assert!(p.locked);
        p.current = "incorrect".into();
        assert!(p.save(dir, true).is_err());
        assert!(Privacy::load(dir).locked);
        let ctx = Context::default();
        let _ = ctx.run(Default::default(), |ctx| p.screen(ctx));
        let input = egui::RawInput {
            events: vec![
                egui::Event::Text("example passphrase".into()),
                egui::Event::Key {
                    key: Key::Enter,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: Modifiers::NONE,
                },
            ],
            ..Default::default()
        };
        let _ = ctx.run(input, |ctx| p.screen(ctx));
        let deadline = Instant::now() + Duration::from_secs(5);
        while p.verify_rx.is_some() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
            let _ = ctx.run(Default::default(), |ctx| p.screen(ctx));
        }
        assert!(!p.covered());
        assert!(p.current.is_empty());
        p.current = "example passphrase".into();
        p.save(dir, true)?;
        assert!(!Privacy::load(dir).covered());
        std::fs::write(file, "bad data")?;
        let p = Privacy::load(dir);
        assert!(p.covered() && p.broken);
        Ok(())
    }
    #[test]
    fn privacy_shortcut_cannot_bypass_idle_or_hidden_lock() {
        let tmp = tempfile::tempdir().unwrap();
        let mut p = Privacy::load(tmp.path());
        let ctx = Context::default();
        let toggle = |p: &mut Privacy| {
            let modifiers = Modifiers::CTRL | Modifiers::SHIFT;
            let raw = egui::RawInput {
                events: vec![egui::Event::Key {
                    key: Key::P,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: Modifiers {
                        command: true,
                        ..modifiers
                    },
                }],
                ..Default::default()
            };
            let _ = ctx.run(raw, |ctx| p.update(ctx, false));
        };
        toggle(&mut p);
        assert!(p.curtain);
        p.credential = Some(Credential {
            salt: [0; 16],
            hash: [0; 32],
            minutes: 1,
        });
        p.last_activity = Instant::now() - Duration::from_secs(61);
        toggle(&mut p);
        assert!(p.locked);
        toggle(&mut p);
        assert!(p.locked);
        p.locked = false;
        p.last_activity = Instant::now();
        p.update(&ctx, true);
        assert!(p.locked);
    }

    #[test]
    fn empty_enter_does_not_increment_attempts_and_focus_loss_does_not_reset_activity() {
        let tmp = tempfile::tempdir().unwrap();
        let mut p = Privacy::load(tmp.path());
        p.credential = Some(Credential {
            salt: [0; 16],
            hash: [0; 32],
            minutes: 5,
        });
        p.locked = true;

        let ctx = Context::default();
        let _ = ctx.run(Default::default(), |ctx| p.screen(ctx));
        for _ in 0..5 {
            let enter = egui::RawInput {
                events: vec![egui::Event::Key {
                    key: Key::Enter,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: Modifiers::NONE,
                }],
                ..Default::default()
            };
            let _ = ctx.run(enter, |ctx| p.screen(ctx));
        }
        assert_eq!(p.attempts, 0);
        assert!(p.verify_rx.is_none());
        assert!(p.retry <= Instant::now());

        // Non-interaction events must not reset idle timer.
        p.locked = false;
        let stale = Instant::now() - Duration::from_secs(30);
        p.last_activity = stale;
        let passive = egui::RawInput {
            events: vec![
                egui::Event::WindowFocused(false),
                egui::Event::PointerGone,
            ],
            ..Default::default()
        };
        let _ = ctx.run(passive, |ctx| p.update(ctx, false));
        assert_eq!(p.last_activity, stale);

        // Genuine user input does reset idle timer.
        let active = egui::RawInput {
            events: vec![egui::Event::PointerMoved(egui::pos2(10.0, 20.0))],
            ..Default::default()
        };
        let _ = ctx.run(active, |ctx| p.update(ctx, false));
        assert!(p.last_activity > stale);
    }
}
