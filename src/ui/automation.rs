use crate::domain::{automation::*, ChatSummary, ChatType, UiCommand};
use chrono::{Local, NaiveDateTime, NaiveTime, TimeZone};
use egui::{Context, Ui};

const FORMAT: &str = "%Y-%m-%d %H:%M";
fn future(minutes: i64) -> String {
    (Local::now() + chrono::Duration::minutes(minutes))
        .format(FORMAT)
        .to_string()
}
fn parse_due(input: &str) -> Option<i64> {
    let dt = NaiveDateTime::parse_from_str(input.trim(), FORMAT).ok()?;
    Local
        .from_local_datetime(&dt)
        .single()
        .filter(|dt| *dt > Local::now())
        .map(|dt| dt.timestamp_millis())
}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum Tab {
    #[default]
    Schedule,
    Reminder,
    Offline,
    Reply,
    Quiet,
}

#[derive(Default)]
pub(super) struct AutomationUi {
    pub open: bool,
    pub data: Snapshot,
    tab: Tab,
    room: String,
    text: String,
    when: String,
    remind_when: String,
    reminder: Option<(String, String, String)>,
    reply_room: String,
    rule: ReplyRule,
    quiet_now: bool,
    daily: bool,
    start: String,
    end: String,
    pending: Option<Change>,
    error: Option<String>,
}

impl AutomationUi {
    pub fn load(&mut self, data: Snapshot) {
        let quiet = &data.prefs.quiet;
        if self.start.is_empty() && self.end.is_empty() || self.data.prefs.quiet != *quiet {
            self.quiet_now = quiet.now;
            self.daily = quiet.period.is_some();
            (self.start, self.end) = quiet
                .period
                .map(|(a, b)| (a.format("%H:%M").to_string(), b.format("%H:%M").to_string()))
                .unwrap_or_else(|| ("22:00".into(), "07:00".into()));
        }
        self.data = data;
    }
    pub fn show(&mut self, mid: Option<&str>) {
        if self.text.is_empty() {
            self.room = mid.unwrap_or_default().into();
            self.when = future(10);
        }
        self.open = true;
        self.tab = Tab::Schedule;
    }
    pub fn remind(&mut self, mid: String, id: String, preview: String) {
        self.reminder = Some((mid, id, preview));
        self.remind_when = future(10);
        self.open = true;
        self.tab = Tab::Reminder;
    }
    pub fn clear_reminder_for(&mut self, message_id: &str) {
        if self
            .reminder
            .as_ref()
            .is_some_and(|(_, id, _)| id == message_id)
        {
            self.reminder = None;
        }
    }
    pub fn saved(&mut self, result: Result<(), String>) {
        let change = self.pending.take();
        self.error = result.err();
        if self.error.is_none() {
            match change {
                Some(Change::Schedule { .. }) => self.text.clear(),
                Some(Change::Remind { .. }) => self.reminder = None,
                _ => {}
            }
        }
    }
    pub fn has_status(&self) -> bool {
        self.data.prefs.quiet.active()
            || self
                .data
                .jobs
                .iter()
                .any(|j| j.fired || j.kind == JobKind::Offline)
    }
    pub fn status(&mut self, ui: &mut Ui) {
        let count = self.data.jobs.iter().filter(|j| j.fired).count();
        let queued = self
            .data
            .jobs
            .iter()
            .filter(|j| j.kind == JobKind::Offline)
            .count();
        if count > 0 && ui.small_button(format!("ถึงเวลาเตือน {count}")).clicked()
        {
            self.tab = Tab::Reminder;
            self.open = true;
        }
        if queued > 0 && ui.small_button(format!("รอส่ง {queued}")).clicked() {
            self.tab = Tab::Offline;
            self.open = true;
        }
        if self.data.prefs.quiet.active() && ui.small_button("ห้ามรบกวน").clicked()
        {
            self.tab = Tab::Quiet;
            self.open = true;
        }
    }
    fn time_editor(&mut self, ui: &mut Ui, label: &str) -> Option<i64> {
        let value = if self.tab == Tab::Reminder {
            &mut self.remind_when
        } else {
            &mut self.when
        };
        if value.is_empty() {
            *value = future(10);
        }
        ui.label("เวลาท้องถิ่น YYYY-MM-DD HH:MM");
        ui.horizontal_wrapped(|ui| {
            ui.add(egui::TextEdit::singleline(&mut *value).desired_width(155.));
            for (name, min) in [("+5 นาที", 5), ("+1 ชม.", 60), ("+24 ชม.", 1440)] {
                if ui.small_button(name).clicked() {
                    *value = future(min);
                }
            }
        });
        let due = parse_due(value);
        if due.is_none() {
            ui.colored_label(ui.visuals().error_fg_color, "ระบุวันและเวลาในอนาคตให้ถูกต้อง");
        }
        if ui
            .add_enabled(due.is_some(), egui::Button::new(label))
            .clicked()
        {
            return due;
        }
        None
    }
    pub fn window(
        &mut self,
        ctx: &Context,
        chats: &[ChatSummary],
        account: &str,
        send: &mut impl FnMut(UiCommand),
    ) {
        if !self.open {
            return;
        }
        let mut open = true;
        let mut change = None;
        let name = |mid: &str| {
            chats
                .iter()
                .find(|c| c.chat_mid == mid)
                .map(|c| c.name.clone())
                .unwrap_or_else(|| mid.to_owned())
        };
        let window = egui::Window::new("งานอัตโนมัติ")
            .open(&mut open)
            .default_width(480.)
            .vscroll(true);
        window.show(ctx, |ui| {
            ui.add_enabled_ui(self.pending.is_none(), |ui| {
                ui.horizontal_wrapped(|ui| {
                    for (tab, label) in [
                        (Tab::Schedule, "ตั้งเวลาส่ง"),
                        (Tab::Reminder, "เตือนฉัน"),
                        (Tab::Offline, "คิวออฟไลน์"),
                        (Tab::Reply, "ตอบอัตโนมัติ"),
                        (Tab::Quiet, "ห้ามรบกวน"),
                    ] {
                        if ui.selectable_value(&mut self.tab, tab, label).changed() {
                            self.error = None;
                        }
                    }
                });
                ui.separator();
                if let Some(e) = &self.error {
                    ui.colored_label(ui.visuals().error_fg_color, e);
                }
                let kind = match self.tab {
                    Tab::Schedule => {
                        ui.small("เปิดแอปไว้หรือย่อไว้ในถาดระบบ งานที่เลยเวลาจะส่งเมื่อออนไลน์อีกครั้ง");
                        egui::ComboBox::from_id_salt("schedule_room")
                            .selected_text(if self.room.is_empty() {
                                "เลือกห้อง".into()
                            } else {
                                name(&self.room)
                            })
                            .show_ui(ui, |ui| {
                                for c in chats {
                                    ui.selectable_value(&mut self.room, c.chat_mid.clone(), &c.name);
                                }
                            });
                        ui.add(
                            egui::TextEdit::multiline(&mut self.text)
                                .desired_rows(3)
                                .desired_width(f32::INFINITY)
                                .hint_text("ข้อความที่จะส่ง"),
                        );
                        if !self.room.is_empty() && !self.text.trim().is_empty() {
                            if let Some(due) = self.time_editor(ui, &format!("ตั้งเวลาส่งถึง {}", name(&self.room))) {
                                change = Some(Change::Schedule {
                                    chat_mid: self.room.clone(),
                                    body: self.text.clone(),
                                    due,
                                });
                            }
                        }
                        JobKind::Scheduled
                    }
                    Tab::Reminder => {
                        if let Some((chat_mid, message_id, preview)) = self.reminder.clone() {
                            ui.strong(name(&chat_mid));
                            ui.label(preview);
                            if let Some(due) = self.time_editor(ui, "ตั้งเตือน") {
                                change = Some(Change::Remind { chat_mid, message_id, due });
                            }
                            if ui.small_button("ยกเลิกการตั้งเตือน").clicked() {
                                self.reminder = None;
                            }
                        } else {
                            ui.label("คลิกขวาที่ข้อความ แล้วเลือก “เตือนฉัน”");
                        }
                        JobKind::Reminder
                    }
                    Tab::Offline => {
                        ui.label("ข้อความที่ยังไม่ได้ส่งจะส่งตามลำดับเมื่อออนไลน์อีกครั้ง หากยืนยันผลไม่ได้ ให้ตรวจแชตก่อนกดส่งซ้ำเอง");
                        JobKind::Offline
                    }
                    Tab::Reply => {
                        ui.label("ตอบเมื่อข้อความใหม่มีคำสำคัญ จำกัดหนึ่งครั้งต่อแชตส่วนตัวใน 30 นาที");
                        egui::ComboBox::from_id_salt("reply_room")
                            .selected_text(if self.reply_room.is_empty() {
                                "เลือกแชตส่วนตัว".into()
                            } else {
                                name(&self.reply_room)
                            })
                            .show_ui(ui, |ui| {
                                for c in chats.iter().filter(|c| c.chat_type == ChatType::User && c.chat_mid != account) {
                                    if ui.selectable_value(&mut self.reply_room, c.chat_mid.clone(), &c.name).changed() {
                                        self.rule = self.data.prefs.rules.get(&c.chat_mid).cloned().unwrap_or_default();
                                    }
                                }
                            });
                        ui.add(egui::TextEdit::singleline(&mut self.rule.keyword).hint_text("คำสำคัญ"));
                        ui.add(egui::TextEdit::multiline(&mut self.rule.text).desired_rows(2).hint_text("ข้อความตอบกลับ"));
                        if ui
                            .add_enabled(
                                !self.reply_room.is_empty() && !self.rule.text.trim().is_empty() && !self.rule.keyword.trim().is_empty(),
                                egui::Button::new("บันทึกและเปิดใช้"),
                            )
                            .clicked()
                        {
                            change = Some(Change::Reply {
                                chat_mid: self.reply_room.clone(),
                                rule: Some(self.rule.clone()),
                            });
                        }
                        ui.separator();
                        for (mid, rule) in &self.data.prefs.rules {
                            ui.horizontal_wrapped(|ui| {
                                ui.strong(name(mid));
                                ui.label(&rule.keyword);
                                if ui.small_button("ปิด").clicked() {
                                    change = Some(Change::Reply {
                                        chat_mid: mid.clone(),
                                        rule: None,
                                    });
                                }
                            });
                        }
                        return;
                    }
                    Tab::Quiet => {
                        ui.label("พักเสียงและการแจ้งเตือน งานส่งและตอบกลับยังทำงานตามปกติ");
                        ui.checkbox(&mut self.quiet_now, "ห้ามรบกวนตลอดเวลาจนกว่าจะปิด");
                        ui.checkbox(&mut self.daily, "กำหนดช่วงเวลาทุกวัน (ข้ามเที่ยงคืนได้)");
                        if self.daily {
                            ui.horizontal(|ui| {
                                ui.label("เริ่ม");
                                ui.add(egui::TextEdit::singleline(&mut self.start).desired_width(64.));
                                ui.label("ถึง");
                                ui.add(egui::TextEdit::singleline(&mut self.end).desired_width(64.));
                            });
                        }
                        if ui.button("บันทึก").clicked() {
                            let parse = |s: &str| NaiveTime::parse_from_str(s.trim(), "%H:%M").ok();
                            let period = parse(&self.start).zip(parse(&self.end)).filter(|(a, b)| a != b);
                            if self.daily && period.is_none() {
                                self.error = Some("ระบุเวลา HH:MM สองเวลาที่ต่างกัน".into());
                            } else {
                                change = Some(Change::Quiet(QuietHours {
                                    now: self.quiet_now,
                                    period: if self.daily { period } else { None },
                                }));
                            }
                        }
                        return;
                    }
                };
                ui.separator();
                let mut empty = true;
                for job in self.data.jobs.iter().filter(|j| j.kind == kind) {
                    empty = false;
                    ui.push_id(job.id, |ui| {
                        ui.horizontal_wrapped(|ui| {
                            ui.strong(name(&job.chat_mid));
                            if let Some(time) = Local.timestamp_millis_opt(job.due).single() {
                                ui.label(time.format(FORMAT).to_string());
                            }
                            if job.fired {
                                ui.strong("ถึงเวลาแล้ว");
                            }
                        });
                        ui.label(&job.body);
                        ui.horizontal(|ui| {
                            if let (JobKind::Reminder, Some(id)) = (kind, &job.reference) {
                                if ui.button("ไปยังข้อความ").clicked() {
                                    send(UiCommand::JumpToMessage {
                                        chat_mid: job.chat_mid.clone(),
                                        message_id: id.clone(),
                                    });
                                    self.open = false;
                                }
                            }
                            if ui.small_button(if job.fired { "รับทราบ" } else { "ยกเลิก" }).clicked() {
                                change = Some(Change::Remove(job.id));
                            }
                        });
                        ui.separator();
                    });
                }
                if empty {
                    ui.weak("ยังไม่มีรายการ");
                }
            });
        });
        self.open &= open;
        if let Some(change) = change {
            self.pending = Some(change.clone());
            send(UiCommand::Automation(change));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn automation_forms_keep_separate_times_and_do_not_submit_on_open() {
        let mut ui = AutomationUi::default();
        ui.load(Snapshot::default());
        ui.show(Some("room"));
        ui.text = "scheduled".into();
        ui.when = future(60);
        let expected = ui.when.clone();
        ui.remind("room".into(), "id".into(), "preview".into());
        assert_eq!(ui.when, expected);
        assert!(parse_due(&ui.when).is_some());
        assert!(parse_due("2000-01-01 12:00").is_none());
        assert!(parse_due("invalid").is_none());
        let ctx = Context::default();
        for tab in [
            Tab::Schedule,
            Tab::Reminder,
            Tab::Offline,
            Tab::Reply,
            Tab::Quiet,
        ] {
            ui.tab = tab;
            let _ = ctx.run(Default::default(), |ctx| {
                ui.window(ctx, &[], "me", &mut |_| panic!("unexpected submit"))
            });
        }
    }
}
