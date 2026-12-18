//! Legacy `zwp_text_input_v1` support.
//!
//! Some compositors (notably ChromeOS/Crostini's sommelier) expose the
//! unstable v1 text-input protocol for IME support (keyboard language
//! switching, Thai/English input) but do not implement v3.

use std::ops::Deref;
use std::sync::Mutex;

use sctk::globals::GlobalData;
use sctk::reexports::client::globals::{BindError, GlobalList};
use sctk::reexports::client::protocol::wl_seat::WlSeat;
use sctk::reexports::client::protocol::wl_surface::WlSurface;
use sctk::reexports::client::{delegate_dispatch, Connection, Dispatch, Proxy, QueueHandle};
use sctk::reexports::protocols::wp::text_input::zv1::client::zwp_text_input_manager_v1::ZwpTextInputManagerV1;
use sctk::reexports::protocols::wp::text_input::zv1::client::zwp_text_input_v1::{
    ContentHint, ContentPurpose, Event as TextInputEvent, ZwpTextInputV1,
};

use crate::event::{Ime, WindowEvent};
use crate::platform_impl::wayland;
use crate::platform_impl::wayland::state::WinitState;
use crate::window::ImePurpose;

pub struct TextInputV1State {
    manager: ZwpTextInputManagerV1,
}

impl TextInputV1State {
    pub fn new(
        globals: &GlobalList,
        queue_handle: &QueueHandle<WinitState>,
    ) -> Result<Self, BindError> {
        let manager = globals.bind(queue_handle, 1..=1, GlobalData)?;
        Ok(Self { manager })
    }
}

impl Deref for TextInputV1State {
    type Target = ZwpTextInputManagerV1;

    fn deref(&self) -> &Self::Target {
        &self.manager
    }
}

impl Dispatch<ZwpTextInputManagerV1, GlobalData, WinitState> for TextInputV1State {
    fn event(
        _state: &mut WinitState,
        _proxy: &ZwpTextInputManagerV1,
        _event: <ZwpTextInputManagerV1 as Proxy>::Event,
        _data: &GlobalData,
        _conn: &Connection,
        _qhandle: &QueueHandle<WinitState>,
    ) {
    }
}

#[derive(Clone, Debug)]
pub struct TextInputV1 {
    pub text_input: ZwpTextInputV1,
    pub seat: WlSeat,
}

impl TextInputV1 {
    pub fn set_active_surface(&self, surface: Option<WlSurface>) {
        if let Some(data) = self.text_input.data::<TextInputV1Data>() {
            data.inner.lock().unwrap().surface = surface;
        }
    }

    pub fn is_active(&self) -> bool {
        self.text_input
            .data::<TextInputV1Data>()
            .map(|data| data.inner.lock().unwrap().surface.is_some())
            .unwrap_or(false)
    }

    pub fn set_purpose(&self, purpose: ImePurpose) {
        let (hint, purpose) = match purpose {
            ImePurpose::Normal => (ContentHint::None, ContentPurpose::Normal),
            ImePurpose::Password => (ContentHint::SensitiveData, ContentPurpose::Password),
            ImePurpose::Terminal => (ContentHint::None, ContentPurpose::Terminal),
        };
        self.text_input.set_content_type(hint, purpose);
        self.text_input.commit_state(0);
    }
}

impl Dispatch<ZwpTextInputV1, TextInputV1Data, WinitState> for TextInputV1State {
    fn event(
        state: &mut WinitState,
        _text_input: &ZwpTextInputV1,
        event: <ZwpTextInputV1 as Proxy>::Event,
        data: &TextInputV1Data,
        _conn: &Connection,
        _qhandle: &QueueHandle<WinitState>,
    ) {
        match event {
            TextInputEvent::Enter { surface } => {
                let mut inner = data.inner.lock().unwrap();
                if inner.surface.is_none() {
                    inner.surface = Some(surface);
                }
            }
            TextInputEvent::Leave => {
                let mut inner = data.inner.lock().unwrap();
                if let Some(surface) = inner.surface.take() {
                    let window_id = wayland::make_wid(&surface);
                    state.events_sink.push_window_event(
                        WindowEvent::Ime(Ime::Disabled),
                        window_id,
                    );
                }
            }
            TextInputEvent::PreeditString {
                serial: _,
                text,
                commit,
            } => {
                let window_id = match data.inner.lock().unwrap().surface.as_ref() {
                    Some(surface) => wayland::make_wid(surface),
                    None => return,
                };
                if text.is_empty() {
                    state.events_sink.push_window_event(
                        WindowEvent::Ime(Ime::Preedit(String::new(), None)),
                        window_id,
                    );
                } else {
                    let len = text.len();
                    state.events_sink.push_window_event(
                        WindowEvent::Ime(Ime::Preedit(text, Some((len, len)))),
                        window_id,
                    );
                }
                if !commit.is_empty() {
                    state
                        .events_sink
                        .push_window_event(WindowEvent::Ime(Ime::Commit(commit)), window_id);
                }
            }
            TextInputEvent::CommitString { serial: _, text } => {
                let window_id = match data.inner.lock().unwrap().surface.as_ref() {
                    Some(surface) => wayland::make_wid(surface),
                    None => return,
                };
                if !text.is_empty() {
                    state
                        .events_sink
                        .push_window_event(WindowEvent::Ime(Ime::Commit(text)), window_id);
                }
            }
            // Preedit styling/cursor, keysym, and surrounding-text deletion are not
            // consumed by egui's text editor; raw editing keys still reach the app.
            _ => {}
        }
    }
}

#[derive(Default)]
pub struct TextInputV1Data {
    inner: Mutex<TextInputV1DataInner>,
}

#[derive(Default)]
struct TextInputV1DataInner {
    surface: Option<WlSurface>,
}

delegate_dispatch!(WinitState: [ZwpTextInputManagerV1: GlobalData] => TextInputV1State);
delegate_dispatch!(WinitState: [ZwpTextInputV1: TextInputV1Data] => TextInputV1State);
