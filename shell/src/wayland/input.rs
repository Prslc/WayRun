use std::time::Instant;

use smithay_client_toolkit::seat::keyboard::{KeyEvent, KeyboardHandler, Keysym, Modifiers};
use smithay_client_toolkit::seat::pointer::{
    CursorIcon, PointerEvent, PointerEventKind, PointerHandler, ThemeSpec,
};
use smithay_client_toolkit::seat::{Capability, SeatHandler, SeatState};
use smithay_client_toolkit::shell::WaylandSurface;
use wayland_client::protocol::{wl_keyboard, wl_pointer, wl_seat, wl_surface};
use wayland_client::{Connection, QueueHandle};

use crate::app::{FieldKey, Input, Navigation, PointerStyle};
use wayrun_ui::geom;

use super::{Shell, ime};

/// The wheel's pixels-per-row for the pixel half of a notch.
const WHEEL_ROW_PX: f32 = geom::ROW_H;

impl Shell {
    pub(super) fn sync_cursor(&mut self) {
        let Some(pointer) = self.pointer.as_ref() else {
            return;
        };
        let icon = match self.app.pointer_style() {
            Some(PointerStyle::Text) => CursorIcon::Text,
            Some(PointerStyle::Clickable) => CursorIcon::Pointer,
            Some(PointerStyle::Default) => CursorIcon::Default,
            None => {
                self.cursor_icon = None;
                return;
            }
        };
        if self.cursor_icon == Some(icon) {
            return;
        }
        self.cursor_icon = if pointer.set_cursor(&self.conn, icon).is_ok() {
            Some(icon)
        } else if icon != CursorIcon::Default
            && pointer.set_cursor(&self.conn, CursorIcon::Default).is_ok()
        {
            Some(CursorIcon::Default)
        } else {
            None
        };
    }

    fn key(&mut self, event: &KeyEvent, now: Instant) {
        if self.layer.is_none() {
            return;
        }
        let ctrl = self.modifiers.ctrl;
        let shift = self.modifiers.shift;
        let input = match event.keysym {
            Keysym::v if ctrl => Input::Paste,
            Keysym::a if ctrl => Input::SelectAll,
            Keysym::c if ctrl => Input::Copy { cut: false },
            Keysym::x if ctrl => Input::Copy { cut: true },
            Keysym::Escape => Input::Escape,
            Keysym::Return | Keysym::KP_Enter => Input::Enter {
                shift,
                alt: self.modifiers.alt,
            },
            Keysym::Up => Input::Navigate(Navigation::Up),
            Keysym::Down => Input::Navigate(Navigation::Down),
            Keysym::Page_Up => Input::Navigate(Navigation::PageUp),
            Keysym::Page_Down => Input::Navigate(Navigation::PageDown),
            Keysym::Tab if shift || ctrl => return,
            Keysym::Tab => Input::Complete,
            Keysym::BackSpace => Input::Field(FieldKey::Backspace),
            Keysym::Delete => Input::Field(FieldKey::Delete),
            Keysym::Home => Input::Field(FieldKey::Home { extend: shift }),
            Keysym::End => Input::Field(FieldKey::End { extend: shift }),
            Keysym::Left => Input::Field(FieldKey::Left { extend: shift }),
            Keysym::Right => Input::Field(FieldKey::Right { extend: shift }),
            key if key.is_modifier_key() => return,
            key => {
                let text = typed_text(key, event.utf8.as_deref(), &self.modifiers);
                Input::Field(text.map_or(FieldKey::Unhandled, FieldKey::Text))
            }
        };
        self.handle_input(input, now);
    }
}

fn typed_text<'a>(keysym: Keysym, text: Option<&'a str>, modifiers: &Modifiers) -> Option<&'a str> {
    if modifiers.ctrl || modifiers.alt {
        return None;
    }
    if keysym == Keysym::space {
        return Some(" ");
    }
    text.filter(|text| !text.chars().any(char::is_control))
}

impl SeatHandler for Shell {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seat_state
    }

    fn new_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}

    fn new_capability(
        &mut self,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
        seat: wl_seat::WlSeat,
        capability: Capability,
    ) {
        if capability == Capability::Keyboard && self.keyboard.is_none() {
            self.keyboard = self.seat_state.get_keyboard(qh, &seat, None).ok();
            if self.ime.is_none()
                && let Some(manager) = self.ime_manager.as_ref()
            {
                self.ime = Some(manager.get_text_input(&seat, qh, ime::TextInputData));
            }
        }
        if capability == Capability::Pointer && self.pointer.is_none() {
            let surface = self.compositor_state.create_surface(qh);
            self.pointer = self
                .seat_state
                .get_pointer_with_theme::<Self, ()>(
                    qh,
                    &seat,
                    self.shm.wl_shm(),
                    surface,
                    ThemeSpec::default(),
                )
                .ok();
        }
    }

    fn remove_capability(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _seat: wl_seat::WlSeat,
        capability: Capability,
    ) {
        if capability == Capability::Keyboard
            && let Some(keyboard) = self.keyboard.take()
        {
            keyboard.release();
        }
        if capability == Capability::Pointer {
            self.pointer = None;
            self.cursor_icon = None;
            self.handle_input(Input::Leave, Instant::now());
        }
    }

    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
}

impl KeyboardHandler for Shell {
    fn enter(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _keyboard: &wl_keyboard::WlKeyboard,
        _surface: &wl_surface::WlSurface,
        _serial: u32,
        _raw: &[u32],
        _keysyms: &[Keysym],
    ) {
        self.keyboard_focus = true;
        self.app.caret_visible = true;
    }

    fn leave(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _keyboard: &wl_keyboard::WlKeyboard,
        _surface: &wl_surface::WlSurface,
        _serial: u32,
    ) {
        self.keyboard_focus = false;
    }

    fn press_key(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _keyboard: &wl_keyboard::WlKeyboard,
        _serial: u32,
        event: KeyEvent,
    ) {
        self.key(&event, Instant::now());
    }

    fn release_key(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _keyboard: &wl_keyboard::WlKeyboard,
        _serial: u32,
        _event: KeyEvent,
    ) {
    }

    fn repeat_key(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _keyboard: &wl_keyboard::WlKeyboard,
        _serial: u32,
        event: KeyEvent,
    ) {
        // The compositor's own key repeat drives the field.
        self.key(&event, Instant::now());
    }

    fn update_modifiers(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _keyboard: &wl_keyboard::WlKeyboard,
        _serial: u32,
        modifiers: Modifiers,
        _raw_modifiers: smithay_client_toolkit::seat::keyboard::RawModifiers,
        _layout: u32,
    ) {
        self.modifiers = modifiers;
    }
}

impl PointerHandler for Shell {
    fn pointer_frame(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        pointer: &wl_pointer::WlPointer,
        events: &[PointerEvent],
    ) {
        if self
            .pointer
            .as_ref()
            .is_none_or(|current| current.pointer() != pointer)
        {
            return;
        }
        let now = Instant::now();
        for event in events {
            if self
                .layer
                .as_ref()
                .is_none_or(|layer| layer.wl_surface() != &event.surface)
            {
                continue;
            }
            let (x, y) = (event.position.0 as f32, event.position.1 as f32);
            let input = match event.kind {
                PointerEventKind::Enter { .. } => {
                    // The compositor needs a fresh request with each enter serial.
                    self.cursor_icon = None;
                    Input::Hover(x, y)
                }
                PointerEventKind::Motion { .. } => Input::Hover(x, y),
                PointerEventKind::Leave { .. } => Input::Leave,
                PointerEventKind::Press { button: 0x110, .. } => Input::Click(x, y),
                PointerEventKind::Axis { vertical, .. } => {
                    // A compositor may send both halves of a notch. Count it once.
                    let rows = if vertical.value120 != 0 {
                        vertical.value120 as f32 / 120.0
                    } else if vertical.discrete != 0 {
                        vertical.discrete as f32
                    } else {
                        vertical.absolute as f32 / WHEEL_ROW_PX
                    };
                    Input::Wheel(rows)
                }
                _ => continue,
            };
            self.handle_input(input, now);
        }
        // Crossing the field edge can change the cursor without a redraw.
        self.sync_cursor();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn space_is_text_with_shift_but_without_alt_or_control() {
        for modifiers in [
            Modifiers::default(),
            Modifiers {
                shift: true,
                ..Modifiers::default()
            },
        ] {
            assert_eq!(typed_text(Keysym::space, None, &modifiers), Some(" "));
        }
        for modifiers in [
            Modifiers {
                ctrl: true,
                ..Modifiers::default()
            },
            Modifiers {
                alt: true,
                ..Modifiers::default()
            },
        ] {
            assert_eq!(typed_text(Keysym::space, Some(" "), &modifiers), None);
        }
    }
}
