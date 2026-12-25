use super::{
    apply_local_path, apply_video_preview_path, chat_view, extract_local_path,
    extract_video_preview_path, file_uri, ToastKind,
};
use crate::domain::{
    Attachment, ChatMessage, ChatSummary, DownloadState, ExportFormat, MediaKind, MessageFilter,
    UiCommand, PAGE,
};
use chrono::{Local, NaiveDate, TimeZone};
use egui::{vec2, Button, ComboBox, Context, Image, ScrollArea, Sense, TextEdit, Ui, Window};
use std::{collections::HashSet, path::Path};

type SendCommand<'a> = &'a mut dyn FnMut(UiCommand);

#[derive(Default)]
pub(super) struct Manager {
    pub downloads_open: bool,
    pub jobs: Vec<(Attachment, DownloadState)>,
    pub forwarding: bool,
    pub forward: Option<Forward>,
    pub browser: Browser,
}

#[derive(Default)]
pub(super) struct Forward {
    pub source: String,
    pub messages: Vec<ChatMessage>,
    recipients: HashSet<String>,
    search: String,
}
impl Forward {
    pub fn new(source: String, messages: Vec<ChatMessage>) -> Self {
        Self {
            source,
            messages,
            ..Default::default()
        }
    }
}

#[derive(Default)]
pub(super) struct Browser {
    open: bool,
    filter: MessageFilter,
    start: String,
    end: String,
    applied: MessageFilter,
    request: u64,
    busy: bool,
    more: bool,
    error: Option<String>,
    pub rows: Vec<ChatMessage>,
    requested: HashSet<String>,
    unsent: HashSet<String>,
}

fn date_boundary(raw: &str, end: bool) -> Result<Option<i64>, String> {
    if raw.trim().is_empty() {
        return Ok(None);
    }
    let mut date = NaiveDate::parse_from_str(raw.trim(), "%Y-%m-%d")
        .map_err(|_| "กรอกวันที่ในรูปแบบ YYYY-MM-DD")?;
    if end {
        date = date.succ_opt().ok_or("วันที่สิ้นสุดไม่ถูกต้อง")?;
    }
    let time = Local
        .from_local_datetime(&date.and_hms_opt(0, 0, 0).unwrap())
        .earliest()
        .ok_or("วันที่ไม่ถูกต้อง")?;
    Ok(Some(time.timestamp_millis()))
}

fn name<'a>(chats: &'a [ChatSummary], mid: &'a str) -> &'a str {
    chats
        .iter()
        .find(|c| c.chat_mid == mid)
        .map(|c| c.name.as_str())
        .unwrap_or(mid)
}

fn download(a: &Attachment) -> UiCommand {
    UiCommand::DownloadMedia {
        message_id: a.id.clone(),
        kind: a.kind,
        suggested_filename: a.filename.clone(),
        open_after: false,
    }
}

impl Browser {
    pub fn start(&mut self, room: Option<String>, gallery: bool, send: SendCommand<'_>) {
        self.open = true;
        self.filter = MessageFilter {
            room,
            gallery,
            ..Default::default()
        };
        self.start.clear();
        self.end.clear();
        self.submit(false, send);
    }

    fn submit(&mut self, next: bool, send: SendCommand<'_>) {
        if !next {
            self.requested.clear();
            self.unsent.clear();
            self.rows.clear();
            self.more = false;
            self.busy = false;
            let dates = date_boundary(&self.start, false)
                .and_then(|from| Ok((from, date_boundary(&self.end, true)?)));
            match dates {
                Ok((from, until)) => {
                    if matches!((from,until),(Some(a),Some(b)) if a>=b) {
                        self.error = Some("วันที่เริ่มต้องไม่เกินวันที่สิ้นสุด".into());
                        return;
                    }
                    self.applied = self.filter.clone();
                    self.applied.from = from;
                    self.applied.until = until;
                }
                Err(msg) => {
                    self.error = Some(msg);
                    return;
                }
            }
        }
        let mut filter = self.applied.clone();
        if next {
            filter.before = self.rows.last().map(|m| (m.created_at, m.id.clone()));
        }
        self.request += 1;
        self.busy = true;
        self.error = None;
        send(UiCommand::BrowseMessages {
            request: self.request,
            filter,
        });
    }

    pub fn receive(&mut self, request: u64, mut messages: Vec<ChatMessage>, error: Option<String>) {
        if self.request != request || !self.busy {
            return;
        }
        self.error = error;
        self.busy = false;
        self.more = messages.len() > PAGE;
        messages.truncate(PAGE);
        self.rows.extend(
            messages
                .into_iter()
                .filter(|m| !self.unsent.contains(&m.id)),
        );
    }

    pub fn remove_unsent(&mut self, id: &str) {
        self.rows.retain(|m| m.id != id);
        if self.busy {
            self.unsent.insert(id.to_owned());
        }
    }

    pub fn clear_media_paths(&mut self) {
        for row in &mut self.rows {
            match &mut row.content {
                crate::domain::MessageContent::Image { local_path, .. }
                | crate::domain::MessageContent::Sticker { local_path, .. }
                | crate::domain::MessageContent::Audio { local_path, .. }
                | crate::domain::MessageContent::File { local_path, .. } => {
                    *local_path = None;
                }
                crate::domain::MessageContent::Video {
                    preview_local_path,
                    local_path,
                    ..
                } => {
                    *preview_local_path = None;
                    *local_path = None;
                }
                _ => {}
            }
        }
        self.requested.clear();
    }

    pub fn media(&mut self, key: &str, path: &Path) {
        let Some((prefix, id)) = key.split_once(':') else {
            return;
        };
        if !matches!(prefix, "img" | "vprev" | "media") {
            return;
        }
        for row in &mut self.rows {
            if row.id == id || row.attachment().is_some_and(|a| a.id == id) {
                if prefix == "vprev" {
                    apply_video_preview_path(&mut row.content, path.into());
                } else {
                    apply_local_path(&mut row.content, path.into());
                }
            }
        }
    }

    fn controls(&mut self, ui: &mut Ui, chats: &[ChatSummary], send: SendCommand<'_>) {
        let mut submit = false;
        ui.horizontal_wrapped(|ui| {
            ComboBox::from_id_salt("browse_room")
                .width(185.0)
                .selected_text(
                    self.filter
                        .room
                        .as_deref()
                        .map(|id| name(chats, id))
                        .unwrap_or("ทุกห้อง"),
                )
                .show_ui(ui, |ui| {
                    submit |= ui
                        .selectable_value(&mut self.filter.room, None, "ทุกห้อง")
                        .changed();
                    for c in chats {
                        submit |= ui
                            .selectable_value(
                                &mut self.filter.room,
                                Some(c.chat_mid.clone()),
                                &c.name,
                            )
                            .changed();
                    }
                });
            let types = [
                ("", "ทุกประเภท"),
                ("image", "รูปภาพ"),
                ("video", "วิดีโอ"),
                ("file", "ไฟล์"),
                ("audio", "เสียง"),
                ("text", "ข้อความ"),
                ("sticker", "สติกเกอร์"),
                ("location", "สถานที่"),
                ("flex", "Flex"),
                ("contact", "รายชื่อ"),
                ("call", "การโทร"),
            ];
            ComboBox::from_id_salt("browse_kind")
                .selected_text(
                    types
                        .iter()
                        .find(|t| t.0 == self.filter.kind)
                        .unwrap_or(&types[0])
                        .1,
                )
                .show_ui(ui, |ui| {
                    for (id, label) in
                        types
                            .iter()
                            .take(if self.filter.gallery { 5 } else { types.len() })
                    {
                        submit |= ui
                            .selectable_value(&mut self.filter.kind, id.to_string(), *label)
                            .changed();
                    }
                });
        });
        ui.horizontal_wrapped(|ui| {
            for (field, hint) in [
                (&mut self.filter.query, "คำค้นหรือชื่อไฟล์"),
                (&mut self.filter.sender, "ชื่อผู้ส่ง หรือ ฉัน"),
            ] {
                let resp = ui.add(
                    TextEdit::singleline(field)
                        .desired_width(190.0)
                        .hint_text(hint),
                );
                submit |= resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            }
        });
        ui.horizontal_wrapped(|ui| {
            ui.label("จาก");
            ui.add(
                TextEdit::singleline(&mut self.start)
                    .desired_width(105.0)
                    .hint_text("YYYY-MM-DD"),
            );
            ui.label("ถึง");
            ui.add(
                TextEdit::singleline(&mut self.end)
                    .desired_width(105.0)
                    .hint_text("YYYY-MM-DD"),
            );
            submit |= ui.button("ค้นหา").clicked();
            if ui.button("ล้าง").clicked() {
                self.start(self.filter.room.clone(), self.filter.gallery, send);
            }
        });
        if submit {
            self.submit(false, send);
        }
    }

    fn show(
        &mut self,
        ctx: &Context,
        chats: &[ChatSummary],
        preview: &mut chat_view::ImagePreviewState,
        send: SendCommand<'_>,
        toast: &mut dyn FnMut(String, ToastKind),
    ) {
        if !self.open {
            return;
        }
        let mut open = true;
        let mut jump = false;
        let title = if self.filter.gallery {
            "แกลเลอรีสื่อ"
        } else {
            "ค้นหาขั้นสูง"
        };
        Window::new(title)
            .open(&mut open)
            .default_width(555.0)
            .show(ctx, |ui| {
                self.controls(ui, chats, send);
                ui.separator();
                if let Some(error) = &self.error {
                    ui.colored_label(ui.visuals().error_fg_color, error);
                } else if self.rows.is_empty() && !self.busy {
                    ui.label("ไม่พบข้อความในเครื่อง");
                } else {
                    ui.small(format!("แสดง {} รายการในเครื่อง", self.rows.len()));
                }
                ScrollArea::vertical()
                    .id_salt((
                        "browse",
                        self.applied.room.as_ref(),
                        &self.applied.query,
                        &self.applied.kind,
                    ))
                    .max_height(360.0)
                    .show(ui, |ui| {
                        for msg in &self.rows {
                            ui.push_id(&msg.id, |ui| {
                                ui.horizontal(|ui| {
                                    let a = msg.attachment();
                                    let path = extract_local_path(&msg.content)
                                        .filter(|p| crate::media::is_non_empty_file(p));
                                    if let Some(a) = &a {
                                        let thumb = match a.kind {
                                            MediaKind::Image => path.clone(),
                                            MediaKind::Video => {
                                                extract_video_preview_path(&msg.content)
                                                    .filter(|p| crate::media::is_non_empty_file(p))
                                            }
                                            _ => None,
                                        };
                                        let size = vec2(68.0, 68.0);
                                        if matches!(a.kind, MediaKind::Image | MediaKind::Video) {
                                            let visible = ui.is_rect_visible(
                                                egui::Rect::from_min_size(ui.cursor().min, size),
                                            );
                                            if let Some(p) = thumb.filter(|_| visible) {
                                                if ui
                                                    .add(
                                                        Image::new(file_uri(&p))
                                                            .fit_to_exact_size(size)
                                                            .corner_radius(6)
                                                            .sense(Sense::click()),
                                                    )
                                                    .clicked()
                                                {
                                                    preview.open(p);
                                                }
                                            } else {
                                                ui.allocate_space(size);
                                                if visible && self.requested.insert(a.id.clone()) {
                                                    send(UiCommand::PrefetchMedia {
                                                        message_id: a.id.clone(),
                                                        kind: if a.kind == MediaKind::Video {
                                                            MediaKind::VideoPreview
                                                        } else {
                                                            MediaKind::Image
                                                        },
                                                    });
                                                }
                                            }
                                        }
                                    }
                                    ui.vertical(|ui| {
                                        let sender = if msg.is_outgoing {
                                            "ฉัน"
                                        } else {
                                            msg.sender_name.as_deref().unwrap_or(&msg.sender_mid)
                                        };
                                        let time = Local
                                            .timestamp_millis_opt(msg.created_at)
                                            .single()
                                            .map(|v| v.format("%d/%m/%Y %H:%M").to_string())
                                            .unwrap_or_default();
                                        ui.small(format!(
                                            "{}  ·  {sender}  ·  {time}",
                                            name(chats, &msg.chat_mid)
                                        ));
                                        let text = msg.content.preview_text();
                                        ui.add(egui::Label::new(&text).truncate())
                                            .on_hover_text(&text);
                                        ui.horizontal_wrapped(|ui| {
                                            if ui.small_button("ไปยังข้อความ").clicked()
                                            {
                                                send(UiCommand::JumpToMessage {
                                                    chat_mid: msg.chat_mid.clone(),
                                                    message_id: msg.id.clone(),
                                                });
                                                jump = true;
                                            }
                                            if let Some(a) = a {
                                                if let Some(p) = path {
                                                    if ui.small_button("เปิด").clicked() {
                                                        if a.kind == MediaKind::Image {
                                                            preview.open(p.clone());
                                                        } else {
                                                            chat_view::open_local_file(&p, toast);
                                                        }
                                                    }
                                                    if ui.small_button("บันทึกเป็น…").clicked()
                                                    {
                                                        send(UiCommand::SaveMediaAs {
                                                            message_id: a.id.clone(),
                                                            kind: a.kind,
                                                            suggested_filename: a.filename.clone(),
                                                            cached_path: Some(p),
                                                        });
                                                    }
                                                } else {
                                                    if ui.small_button("ดาวน์โหลด").clicked() {
                                                        send(download(&a));
                                                    }
                                                    if ui.small_button("บันทึกเป็น…").clicked()
                                                    {
                                                        send(UiCommand::SaveMediaAs {
                                                            message_id: a.id.clone(),
                                                            kind: a.kind,
                                                            suggested_filename: a.filename.clone(),
                                                            cached_path: None,
                                                        });
                                                    }
                                                }
                                            }
                                        });
                                    });
                                });
                                ui.separator();
                            });
                        }
                        if self.busy {
                            ui.spinner();
                        } else if self.more && ui.button("โหลดเพิ่มเติม").clicked()
                        {
                            self.submit(true, send);
                        }
                    });
            });
        self.open = open && !jump;
    }
}

impl Manager {
    pub fn dismiss(&mut self) -> bool {
        if self.forward.take().is_some() {
            return true;
        }
        if self.downloads_open {
            self.downloads_open = false;
            return true;
        }
        std::mem::take(&mut self.browser.open)
    }

    pub fn progress(&mut self, attachment: Attachment, state: DownloadState) {
        self.jobs.retain(|(a, _)| a.id != attachment.id);
        self.jobs.insert(0, (attachment, state));
        if self.jobs.len() > 100 {
            if let Some(i) = self.jobs.iter().rposition(|(_, s)| !s.active()) {
                self.jobs.remove(i);
            }
        }
    }

    pub fn windows(
        &mut self,
        ctx: &Context,
        chats: &[ChatSummary],
        preview: &mut chat_view::ImagePreviewState,
        send: SendCommand<'_>,
        toast: &mut dyn FnMut(String, ToastKind),
    ) {
        self.browser.show(ctx, chats, preview, send, toast);
        Window::new("ดาวน์โหลด")
            .open(&mut self.downloads_open)
            .default_width(435.0)
            .show(ctx, |ui| {
                if self.jobs.is_empty() {
                    ui.label("ยังไม่มีการดาวน์โหลดในเซสชันนี้");
                } else if ui.small_button("ล้างประวัติรายการที่สิ้นสุดแล้ว").clicked()
                {
                    self.jobs.retain(|(_, s)| s.active());
                }
                ScrollArea::vertical().max_height(365.0).show(ui, |ui| {
                    for (a, state) in &self.jobs {
                        ui.push_id(&a.id, |ui| {
                            ui.separator();
                            ui.strong(
                                a.filename
                                    .as_deref()
                                    .and_then(crate::media::display_file_name)
                                    .unwrap_or_else(|| {
                                        format!(
                                            "{} · {}",
                                            match a.kind {
                                                MediaKind::File => "ไฟล์",
                                                MediaKind::Image => "รูปภาพ",
                                                MediaKind::Video | MediaKind::VideoPreview => {
                                                    "วิดีโอ"
                                                }
                                                MediaKind::Audio => "เสียง",
                                            },
                                            a.id
                                        )
                                    }),
                            );
                            ui.horizontal_wrapped(|ui| {
                                use DownloadState::*;
                                match state {
                                    Queued | Downloading => {
                                        ui.spinner();
                                        ui.label(if *state == Queued {
                                            "รอคิว"
                                        } else {
                                            "กำลังดาวน์โหลด"
                                        });
                                        if ui.button("ยกเลิก").clicked() {
                                            send(UiCommand::CancelDownload(a.id.clone()));
                                        }
                                    }
                                    Saving => {
                                        ui.label("กำลังบันทึก");
                                    }
                                    Completed(path) if crate::media::is_non_empty_file(path) => {
                                        ui.label("สำเร็จ");
                                        if ui.button("เปิด").clicked() {
                                            chat_view::open_local_file(path, toast);
                                        }
                                        if ui.button("บันทึกเป็น…").clicked()
                                        {
                                            send(UiCommand::SaveMediaAs {
                                                message_id: a.id.clone(),
                                                kind: a.kind,
                                                suggested_filename: a.filename.clone(),
                                                cached_path: Some(path.clone()),
                                            });
                                        }
                                    }
                                    _ => {
                                        ui.label(match state {
                                            Failed(reason) => reason.as_str(),
                                            Cancelled => "ยกเลิกแล้ว",
                                            _ => "ไม่มีไฟล์ในแคช",
                                        });
                                        if ui.button("ลองอีกครั้ง").clicked()
                                        {
                                            send(download(a));
                                        }
                                    }
                                }
                            });
                        });
                    }
                });
            });
        if let Some(f) = &mut self.forward {
            let mut open = true;
            let mut confirmed = false;
            f.recipients
                .retain(|id| chats.iter().any(|c| &c.chat_mid == id));
            Window::new("ส่งต่อข้อความ")
                .open(&mut open)
                .default_width(430.0)
                .show(ctx, |ui| {
                    ui.strong(format!(
                        "จาก {} · {} ข้อความ",
                        name(chats, &f.source),
                        f.messages.len()
                    ));
                    ScrollArea::vertical()
                        .id_salt("forward_preview")
                        .max_height(90.0)
                        .show(ui, |ui| {
                            for m in &f.messages {
                                let preview = m.content.preview_text();
                                ui.add(egui::Label::new(&preview).truncate())
                                    .on_hover_text(preview);
                            }
                        });
                    if f.messages.iter().any(|m| m.attachment().is_some()) {
                        ui.small("อาจดาวน์โหลดสื่อต้นฉบับ วิดีโอและเสียงจะส่งเป็นไฟล์");
                    }
                    ui.separator();
                    ui.add(TextEdit::singleline(&mut f.search).hint_text("ค้นหาห้องปลายทาง"));
                    let q = f.search.trim().to_lowercase();
                    ScrollArea::vertical()
                        .id_salt("forward_rooms")
                        .max_height(205.0)
                        .show(ui, |ui| {
                            for c in chats.iter().filter(|c| {
                                c.chat_mid != f.source && c.name.to_lowercase().contains(&q)
                            }) {
                                let mut checked = f.recipients.contains(&c.chat_mid);
                                if ui
                                    .push_id(&c.chat_mid, |ui| ui.checkbox(&mut checked, &c.name))
                                    .inner
                                    .changed()
                                {
                                    if checked {
                                        f.recipients.insert(c.chat_mid.clone());
                                    } else {
                                        f.recipients.remove(&c.chat_mid);
                                    }
                                }
                            }
                        });
                    let rooms = chats
                        .iter()
                        .filter(|c| f.recipients.contains(&c.chat_mid))
                        .map(|c| c.name.as_str())
                        .collect::<Vec<_>>();
                    ui.label(rooms.join(", "));
                    if ui
                        .add_enabled(
                            !self.forwarding && !rooms.is_empty() && !f.messages.is_empty(),
                            Button::new(format!("ยืนยันส่งต่อไปยัง {} ห้อง", rooms.len())),
                        )
                        .clicked()
                    {
                        send(UiCommand::ForwardMessages {
                            source: f.source.clone(),
                            ids: f.messages.iter().map(|m| m.id.clone()).collect(),
                            recipients: chats
                                .iter()
                                .filter(|c| f.recipients.contains(&c.chat_mid))
                                .map(|c| c.chat_mid.clone())
                                .collect(),
                        });
                        confirmed = true;
                        self.forwarding = true;
                    }
                });
            if !open || confirmed {
                self.forward = None;
            }
        }
    }
}

pub fn export_menu(ui: &mut Ui, mid: &str, send: SendCommand<'_>) {
    ui.menu_button("ส่งออกประวัติ…", |ui| {
        ui.label("เฉพาะประวัติที่มีในเครื่อง ไม่รวมไฟล์แนบ");
        for format in [ExportFormat::Text, ExportFormat::Json, ExportFormat::Html] {
            if ui.button(format.extension().to_uppercase()).clicked() {
                send(UiCommand::ExportChat {
                    chat_mid: mid.into(),
                    format,
                });
                ui.close_menu();
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn inclusive_dates_and_stale_results() {
        assert!(date_boundary("2026-02-29", false).is_err());
        assert_eq!(
            date_boundary("2026-12-31", true),
            date_boundary("2027-01-01", false)
        );
        let mut browser = Browser::default();
        browser.start(None, false, &mut |_| {});
        let first = browser.request;
        browser.start(Some("a".into()), true, &mut |_| {});
        browser.receive(first, vec![], Some("stale".into()));
        assert!(browser.busy && browser.error.is_none());
        browser.start = "2026-05-12".into();
        browser.end = "2026-05-11".into();
        browser.submit(false, &mut |_| {
            panic!("invalid dates should not run a query")
        });
        assert!(browser.error.is_some());
    }

    #[test]
    fn gallery_downloads_and_forward_preview_render_without_sending() {
        let ctx = Context::default();
        let mut manager = Manager::default();
        let mut preview = chat_view::ImagePreviewState::default();
        let msg = ChatMessage {
            id: "m".into(),
            chat_mid: "a".into(),
            sender_mid: "s".into(),
            sender_name: None,
            is_outgoing: false,
            content: crate::domain::MessageContent::File {
                message_id: "m".into(),
                file_name: "แผนงาน.pdf".into(),
                file_size: 123,
                local_path: None,
            },
            created_at: 123,
            is_e2ee: false,
            reply_to_message_id: None,
            is_unsent: false,
            reactions: vec![],
        };
        let attachment = msg.attachment().unwrap();
        manager.browser.start(Some("a".into()), true, &mut |_| {});
        manager
            .browser
            .receive(manager.browser.request, vec![msg.clone()], None);
        manager.forward = Some(Forward::new("a".into(), vec![msg]));
        manager.downloads_open = true;
        manager.progress(attachment.clone(), DownloadState::Queued);
        manager.progress(attachment, DownloadState::Cancelled);
        assert_eq!(manager.jobs.len(), 1);
        for _ in 0..2 {
            let out = ctx.run(Default::default(), |ctx| {
                manager.windows(
                    ctx,
                    &[],
                    &mut preview,
                    &mut |_| panic!("unexpected command"),
                    &mut |_, _| {},
                );
            });
            assert!(!out.shapes.is_empty());
        }
    }
}
