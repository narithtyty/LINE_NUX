use crate::domain::{ChatTools, SearchHit, UiCommand};
use egui::{Button, Context, ScrollArea, TextEdit, Ui, Window};

#[derive(Default)]
pub(super) struct Organizer {
    pub data: ChatTools,
    pub saved: Vec<SearchHit>,
    pub folder: Option<String>,
    pub saved_open: bool,
    pub replies_open: bool,
    pub dirty: bool,
    folders_open: bool,
    folder_name: String,
    rename: Option<String>,
    title: String,
    body: String,
    editing: Option<String>,
    query: String,
}

impl Organizer {
    /// Dismiss the top-most open organizer window, returning `true` if one was closed.
    pub fn dismiss(&mut self) -> bool {
        if self.replies_open {
            self.replies_open = false;
            return true;
        }
        if self.saved_open {
            self.saved_open = false;
            return true;
        }
        if self.folders_open {
            self.folders_open = false;
            return true;
        }
        false
    }

    /// Close all open organizer windows immediately (e.g. on logout).
    pub fn close_all(&mut self) {
        self.replies_open = false;
        self.saved_open = false;
        self.folders_open = false;
    }

    pub fn append_reply(draft: &mut String, text: &str) {
        if !draft.is_empty() && !draft.ends_with('\n') {
            draft.push('\n');
        }
        draft.push_str(text);
    }

    pub fn includes(&self, mid: &str) -> bool {
        self.folder
            .as_ref()
            .and_then(|name| self.data.folders.get(name))
            .is_none_or(|members| members.contains(mid))
    }

    pub fn sidebar(&mut self, ui: &mut Ui) {
        ui.horizontal_wrapped(|ui| {
            ui.add_space(6.0);
            egui::ComboBox::from_id_salt("chat_folder")
                .width(108.0)
                .selected_text(self.folder.as_deref().unwrap_or("ทุกโฟลเดอร์"))
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut self.folder, None, "ทุกโฟลเดอร์");
                    for (name, members) in &self.data.folders {
                        ui.selectable_value(
                            &mut self.folder,
                            Some(name.clone()),
                            format!("{name} ({})", members.len()),
                        );
                    }
                    ui.separator();
                    if ui.button("จัดการโฟลเดอร์").clicked() {
                        self.folders_open = true;
                        ui.close_menu();
                    }
                });
            if ui
                .button(format!("บันทึกไว้ ({})", self.saved.len()))
                .on_hover_text("Ctrl+B")
                .clicked()
            {
                self.saved_open = true;
            }
        });
    }

    pub fn membership(&mut self, ui: &mut Ui, mid: &str) {
        ui.menu_button("จัดเข้าโฟลเดอร์", |ui| {
            for (name, members) in &mut self.data.folders {
                let mut enabled = members.contains(mid);
                if ui.checkbox(&mut enabled, name).changed() {
                    if enabled {
                        members.insert(mid.to_owned());
                    } else {
                        members.remove(mid);
                    }
                    self.dirty = true;
                }
            }
            if ui.button("จัดการโฟลเดอร์").clicked() {
                self.folders_open = true;
                ui.close_menu();
            }
        });
    }

    fn save_folder(&mut self) {
        let name = self.folder_name.trim().to_string();
        if name.is_empty() || self.data.folders.contains_key(&name) {
            return;
        }
        let members = self
            .rename
            .take()
            .and_then(|old| {
                if self.folder.as_ref() == Some(&old) {
                    self.folder = Some(name.clone());
                }
                self.data.folders.remove(&old)
            })
            .unwrap_or_default();
        self.data.folders.insert(name, members);
        self.folder_name.clear();
        self.dirty = true;
    }

    fn folders(&mut self, ui: &mut Ui) {
        ui.label("คลิกขวาที่ห้องแชตเพื่อจัดเข้าโฟลเดอร์ได้มากกว่าหนึ่งรายการ");
        ui.horizontal_wrapped(|ui| {
            ui.add(
                TextEdit::singleline(&mut self.folder_name)
                    .hint_text("ชื่อโฟลเดอร์")
                    .char_limit(40),
            );
            let name = self.folder_name.trim();
            let valid = !name.is_empty() && !self.data.folders.contains_key(name);
            if ui
                .add_enabled(
                    valid,
                    Button::new(if self.rename.is_some() {
                        "เปลี่ยนชื่อ"
                    } else {
                        "สร้าง"
                    }),
                )
                .clicked()
            {
                self.save_folder();
            }
            if self.rename.is_some() && ui.button("ยกเลิก").clicked() {
                self.rename = None;
                self.folder_name.clear();
            }
        });
        let mut delete = None;
        for (name, members) in &self.data.folders {
            ui.separator();
            ui.horizontal_wrapped(|ui| {
                ui.label(format!("{name} · {} ห้อง", members.len()));
                if ui.small_button("แก้ไข").clicked() {
                    self.rename = Some(name.clone());
                    self.folder_name = name.clone();
                }
                ui.menu_button("ลบ", |ui| {
                    if ui.button("ลบเฉพาะโฟลเดอร์ เก็บห้องแชตไว้").clicked()
                    {
                        delete = Some(name.clone());
                        ui.close_menu();
                    }
                });
            });
        }
        if let Some(old) = delete {
            if self.folder.as_ref() == Some(&old) {
                self.folder = None;
            }
            if self.rename.as_ref() == Some(&old) {
                self.rename = None;
                self.folder_name.clear();
            }
            self.data.folders.remove(&old);
            self.dirty = true;
        }
    }

    fn saved_list(&mut self, ui: &mut Ui, send: &mut dyn FnMut(UiCommand)) -> bool {
        ui.add(TextEdit::singleline(&mut self.query).hint_text("ค้นหาชื่อแชตหรือข้อความ"));
        let query = self.query.trim().to_lowercase();
        if self.saved.is_empty() {
            ui.label("คลิกขวาที่ข้อความแล้วเลือก บันทึกข้อความ");
        }
        for hit in &self.saved {
            if !hit.chat_name.to_lowercase().contains(&query)
                && !hit.snippet.to_lowercase().contains(&query)
            {
                continue;
            }
            ui.separator();
            ui.horizontal_wrapped(|ui| {
                ui.strong(&hit.chat_name);
                ui.small(super::format_timestamp_short(hit.created_at));
                if ui.small_button("นำออก").clicked() {
                    send(UiCommand::SetSavedMessage {
                        message_id: hit.message_id.clone(),
                        saved: false,
                    });
                }
            });
            if ui.link(&hit.snippet).clicked() {
                send(UiCommand::JumpToMessage {
                    chat_mid: hit.chat_mid.clone(),
                    message_id: hit.message_id.clone(),
                });
                return true;
            }
        }
        false
    }

    fn replies(&mut self, ui: &mut Ui, can_insert: bool) -> Option<String> {
        ui.label("เลือกข้อความเพื่อแทรกในร่าง แล้วตรวจทานก่อนส่ง");
        let mut delete = None;
        let mut insert = None;
        for (title, text) in &self.data.replies {
            ui.separator();
            ui.horizontal_wrapped(|ui| {
                if ui.add_enabled(can_insert, Button::new(title)).clicked() {
                    insert = Some(text.clone());
                }
                if ui.small_button("แก้ไข").clicked() {
                    self.editing = Some(title.clone());
                    self.title = title.clone();
                    self.body = text.clone();
                }
                ui.menu_button("ลบ", |ui| {
                    if ui.button("ยืนยันการลบ").clicked() {
                        delete = Some(title.clone());
                        ui.close_menu();
                    }
                });
            });
            ui.add(egui::Label::new(text).truncate())
                .on_hover_text(text);
        }
        if let Some(title) = delete {
            self.data.replies.remove(&title);
            if self.editing.as_ref() == Some(&title) {
                self.reset_editor();
            }
            self.dirty = true;
        }
        ui.separator();
        ui.add(
            TextEdit::singleline(&mut self.title)
                .hint_text("ชื่อข้อความ เช่น แจ้งกำหนดส่ง")
                .char_limit(60),
        );
        ui.add(
            TextEdit::multiline(&mut self.body)
                .desired_rows(3)
                .hint_text("ข้อความตอบกลับ"),
        );
        ui.horizontal(|ui| {
            let key = self.title.trim().to_owned();
            let valid = !key.is_empty()
                && !self.body.trim().is_empty()
                && (!self.data.replies.contains_key(&key) || self.editing.as_ref() == Some(&key));
            if ui
                .add_enabled(
                    valid,
                    Button::new(if self.editing.is_some() {
                        "บันทึกการแก้ไข"
                    } else {
                        "เพิ่มข้อความ"
                    }),
                )
                .clicked()
            {
                if let Some(old) = self.editing.take() {
                    self.data.replies.remove(&old);
                }
                self.data.replies.insert(key, self.body.clone());
                self.reset_editor();
                self.dirty = true;
            }
            if self.editing.is_some() && ui.button("ยกเลิก").clicked() {
                self.reset_editor();
            }
        });
        insert
    }

    fn reset_editor(&mut self) {
        self.title.clear();
        self.body.clear();
        self.editing = None;
    }

    pub fn windows(
        &mut self,
        ctx: &Context,
        can_insert: bool,
        send: &mut dyn FnMut(UiCommand),
    ) -> Option<String> {
        let mut open = self.folders_open;
        Window::new("จัดการโฟลเดอร์")
            .open(&mut open)
            .default_width(360.0)
            .show(ctx, |ui| {
                ScrollArea::vertical()
                    .max_height(380.0)
                    .show(ui, |ui| self.folders(ui));
            });
        self.folders_open = open;
        let mut open = self.saved_open;
        let mut jumped = false;
        Window::new("ข้อความที่บันทึกไว้")
            .open(&mut open)
            .default_width(380.0)
            .show(ctx, |ui| {
                jumped = ScrollArea::vertical()
                    .max_height(420.0)
                    .show(ui, |ui| self.saved_list(ui, send))
                    .inner;
            });
        self.saved_open = open && !jumped;
        let mut open = self.replies_open;
        let mut insert = None;
        Window::new("ข้อความตอบกลับสำเร็จรูป")
            .open(&mut open)
            .default_width(380.0)
            .show(ctx, |ui| {
                insert = ScrollArea::vertical()
                    .max_height(420.0)
                    .show(ui, |ui| self.replies(ui, can_insert))
                    .inner;
            });
        self.replies_open = open && insert.is_none();
        insert
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rename_preserves_membership_and_active_filter() {
        let mut tools = Organizer {
            folder_name: " งาน ".into(),
            ..Default::default()
        };
        tools.save_folder();
        tools
            .data
            .folders
            .get_mut("งาน")
            .unwrap()
            .insert("a".into());
        tools.folder = Some("งาน".into());
        assert!(!tools.includes("b"));
        tools.rename = tools.folder.clone();
        tools.folder_name = "ลูกค้า".into();
        tools.save_folder();
        assert_eq!(tools.folder.as_deref(), Some("ลูกค้า"));
        assert!(tools.includes("a") && !tools.includes("b"));
        tools.folder_name = "ลูกค้า".into();
        tools.save_folder();
        assert!(tools.includes("a"));
        tools.folder = None;
        assert!(tools.includes("b"));
    }

    #[test]
    fn quick_reply_preserves_unsent_draft_and_newlines() {
        let mut draft = String::new();
        Organizer::append_reply(&mut draft, "สวัสดี");
        Organizer::append_reply(&mut draft, "รับทราบครับ\n");
        Organizer::append_reply(&mut draft, "ขอบคุณ");
        assert_eq!(draft, "สวัสดี\nรับทราบครับ\nขอบคุณ");
    }

    #[test]
    fn organizer_windows_render_without_sending_commands() {
        let ctx = Context::default();
        let mut tools = Organizer {
            folders_open: true,
            saved_open: true,
            replies_open: true,
            ..Default::default()
        };
        tools.data.folders.insert("งาน".into(), Default::default());
        tools.data.replies.insert("ตอบ".into(), "ขอบคุณ".into());
        tools.saved.push(SearchHit {
            message_id: "m".into(),
            chat_mid: "a".into(),
            chat_name: "A".into(),
            snippet: "hello".into(),
            created_at: 1,
        });
        for _ in 0..2 {
            let output = ctx.run(Default::default(), |ctx| {
                assert!(tools
                    .windows(ctx, true, &mut |_| panic!("unexpected command"))
                    .is_none());
            });
            assert!(!output.shapes.is_empty());
        }
    }
}
