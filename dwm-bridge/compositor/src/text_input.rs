//! zwp_text_input_v3, driven by the Windows input method.
//!
//! Smithay's own implementation expects a Wayland input-method client on the
//! other side; here that role is played by the Windows host.

use crate::state::App;
use bridge_proto::Rect;
use smithay::reexports::{
    wayland_protocols::wp::text_input::zv3::server::{
        zwp_text_input_manager_v3::{self, ZwpTextInputManagerV3},
        zwp_text_input_v3::{self, ContentPurpose, ZwpTextInputV3},
    },
    wayland_server::{
        backend::ClientId, protocol::wl_surface::WlSurface, Client, DataInit, Dispatch, DisplayHandle,
        GlobalDispatch, New, Resource, WEnum,
    },
};

#[derive(Default, Clone, Copy)]
struct State {
    enabled: bool,
    rect: Rect,
    /// Passwords must not go through an input method.
    secret: bool,
}

struct Instance {
    handle: ZwpTextInputV3,
    pending: State,
    current: State,
    /// Number of commits so far, echoed in `done`.
    commits: u32,
}

#[derive(Default)]
pub struct TextInputs {
    instances: Vec<Instance>,
    focus: Option<WlSurface>,
}

impl TextInputs {
    pub fn init(dh: &DisplayHandle) -> Self {
        dh.create_global::<App, ZwpTextInputManagerV3, _>(1, ());
        Self::default()
    }

    pub fn set_focus(&mut self, focus: Option<WlSurface>) {
        if self.focus == focus {
            return;
        }
        if let Some(old) = std::mem::replace(&mut self.focus, focus.clone()) {
            for i in self.instances.iter_mut().filter(|i| i.handle.id().same_client_as(&old.id())) {
                if old.is_alive() {
                    i.handle.leave(&old);
                }
                i.current = State::default();
                i.pending = State::default();
            }
        }
        if let Some(new) = focus {
            for i in self.instances.iter().filter(|i| i.handle.id().same_client_as(&new.id())) {
                i.handle.enter(&new);
            }
        }
    }

    fn active(&self) -> Option<(&Instance, &WlSurface)> {
        let focus = self.focus.as_ref()?;
        let i = self
            .instances
            .iter()
            .find(|i| i.current.enabled && i.handle.id().same_client_as(&focus.id()))?;
        Some((i, focus))
    }

    /// Surface and cursor rectangle of the text field that should get the IME.
    pub fn field(&self) -> Option<(&WlSurface, Rect)> {
        let (i, surface) = self.active()?;
        (!i.current.secret).then_some((surface, i.current.rect))
    }

    pub fn preedit(&self, text: String, cursor: i32) {
        if let Some((i, _)) = self.active() {
            let text = (!text.is_empty()).then_some(text);
            i.handle.preedit_string(text, cursor, cursor);
            i.handle.done(i.commits);
        }
    }

    /// Returns false if there is no text field to take the text.
    pub fn commit(&self, text: &str) -> bool {
        if let Some((i, _)) = self.active() {
            i.handle.commit_string(Some(text.into()));
            i.handle.done(i.commits);
            return true;
        }
        false
    }
}

impl GlobalDispatch<ZwpTextInputManagerV3, ()> for App {
    fn bind(
        _: &mut Self,
        _: &DisplayHandle,
        _: &Client,
        resource: New<ZwpTextInputManagerV3>,
        _: &(),
        init: &mut DataInit<'_, Self>,
    ) {
        init.init(resource, ());
    }
}

impl Dispatch<ZwpTextInputManagerV3, ()> for App {
    fn request(
        app: &mut Self,
        _: &Client,
        _: &ZwpTextInputManagerV3,
        request: zwp_text_input_manager_v3::Request,
        _: &(),
        _: &DisplayHandle,
        init: &mut DataInit<'_, Self>,
    ) {
        if let zwp_text_input_manager_v3::Request::GetTextInput { id, .. } = request {
            let handle = init.init(id, ());
            if let Some(f) = &app.text_inputs.focus {
                if f.id().same_client_as(&handle.id()) {
                    handle.enter(f);
                }
            }
            app.text_inputs.instances.push(Instance {
                handle,
                pending: State::default(),
                current: State::default(),
                commits: 0,
            });
        }
    }
}

impl Dispatch<ZwpTextInputV3, ()> for App {
    fn request(
        app: &mut Self,
        _: &Client,
        resource: &ZwpTextInputV3,
        request: zwp_text_input_v3::Request,
        _: &(),
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        use zwp_text_input_v3::Request;
        let Some(i) = app.text_inputs.instances.iter_mut().find(|i| i.handle == *resource) else { return };
        match request {
            Request::Enable => i.pending = State { enabled: true, ..Default::default() },
            Request::Disable => i.pending = State::default(),
            Request::SetCursorRectangle { x, y, width: w, height: h } => i.pending.rect = Rect { x, y, w, h },
            Request::SetContentType { purpose, .. } => {
                i.pending.secret =
                    matches!(purpose, WEnum::Value(ContentPurpose::Password | ContentPurpose::Pin));
            }
            Request::Commit => {
                i.commits = i.commits.wrapping_add(1);
                i.current = i.pending;
                app.sync_text_input();
            }
            _ => {}
        }
    }

    fn destroyed(app: &mut Self, _: ClientId, resource: &ZwpTextInputV3, _: &()) {
        app.text_inputs.instances.retain(|i| i.handle != *resource);
        app.sync_text_input();
    }
}
