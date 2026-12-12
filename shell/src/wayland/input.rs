use std::time::Instant;

use smithay_client_toolkit::seat::keyboard::{KeyEvent, KeyboardHandler, Keysym, Modifiers};
use smithay_client_toolkit::seat::pointer::{PointerEvent, PointerEventKind, PointerHandler};
use smithay_client_toolkit::seat::{Capability, SeatHandler, SeatState};
use wayland_client::protocol::{wl_keyboard, wl_pointer, wl_seat, wl_surface};
use wayland_client::{Connection, QueueHandle};

use crate::app;
use crate::session::clipboard;
use wayrun_ui::geom;

use super::{Shell, ime};

/// The wheel's pixels-per-row for the pixel half of a notch.
const WHEEL_ROW_PX: f32 = geom::ROW_H;

impl Shell {
    fn key(&mut self, event: &KeyEvent, now: Instant) {
        if self.layer.is_none() {
            return;
        }
        let control = self.modifiers.ctrl;
        let selection = (self.app.caret, self.app.anchor);
        // Shift extends a selection instead of collapsing it, and opens the
        // action panel on Enter.
        let shift = self.modifiers.shift;

        if control {
            match event.keysym {
                Keysym::v => {
                    // The read is blocking, so it happens on a worker thread and
                    // comes back through `on_paste`.
                    clipboard::read(&self.paste_jobs, self.paste_generation);
                    return;
                }
                Keysym::a => {
                    self.app.select_all();
                    if selection != (self.app.caret, self.app.anchor) {
                        self.ime_field_edited();
                    }
                    self.redraw();
                    return;
                }
                // The shell owns no clipboard: Ctrl+C/X hand the selection to the
                // core's `copy` verb, which writes it with `wl-copy`.
                Keysym::c => {
                    self.copy_selection();
                    return;
                }
                Keysym::x => {
                    if self.copy_selection() {
                        self.app.delete_selection();
                        self.ime_field_edited();
                        self.redraw();
                        self.query_changed();
                    }
                    return;
                }
                _ => {}
            }
        }

        // The action panel owns the keyboard while open; a key it does not use
        // dismisses it and falls through to the field.
        if self.app.menu.is_some() {
            match event.keysym {
                Keysym::Escape => {
                    // Escape leaves one submenu at a time, and the panel at the top.
                    if self.app.menu_back() {
                        self.retarget_panel(now);
                    }
                    return;
                }
                Keysym::Return | Keysym::KP_Enter if shift => {
                    self.close_panel(now);
                    return;
                }
                // Alt+Enter remembers the highlighted action as its plugin's
                // default (or clears it). A non-defaultable action is ignored.
                Keysym::Return | Keysym::KP_Enter if self.modifiers.alt => {
                    self.toggle_default();
                    return;
                }
                Keysym::Return | Keysym::KP_Enter => {
                    self.menu_enter(now);
                    return;
                }
                Keysym::Up => {
                    self.app.menu_up();
                    self.redraw();
                    return;
                }
                Keysym::Down => {
                    self.app.menu_down();
                    self.redraw();
                    return;
                }
                Keysym::Page_Up => {
                    self.app.menu_page_up();
                    self.redraw();
                    return;
                }
                Keysym::Page_Down => {
                    self.app.menu_page_down();
                    self.redraw();
                    return;
                }
                // Completion belongs to the field, not the open panel.
                Keysym::Tab => return,
                // A modifier on its own is not a command. Closing here would let
                // the Shift of a Shift+Enter undo the close it is part of.
                _ if event.keysym.is_modifier_key() => return,
                _ => self.close_panel(now),
            }
        }

        // `redraw` is "something visible changed"; `edited` is narrower, and only
        // a query change may send a search, so navigation never re-searches.
        let mut redraw = true;
        let mut edited = false;
        match event.keysym {
            Keysym::Escape => {
                self.dismiss(now);
                return;
            }
            Keysym::Return | Keysym::KP_Enter => {
                if shift {
                    self.open_panel(now);
                } else if let Some(launch) = self.app.submit_row() {
                    self.launch_row(launch, now);
                }
                return;
            }
            Keysym::BackSpace => {
                let before = self.app.query.len();
                self.app.backspace();
                edited = self.app.query.len() != before;
            }
            Keysym::Delete => {
                let before = self.app.query.len();
                self.app.delete();
                edited = self.app.query.len() != before;
            }
            Keysym::Home if shift => self.app.extend_home(),
            Keysym::Home => self.app.home(),
            Keysym::End if shift => self.app.extend_end(),
            Keysym::End => self.app.end(),
            Keysym::Left if shift => self.app.extend_left(),
            Keysym::Left => self.app.left(),
            Keysym::Right if shift => self.app.extend_right(),
            Keysym::Right => self.app.right(),
            Keysym::Up => self.app.up(),
            Keysym::Down => self.app.down(),
            Keysym::Page_Up => self.app.page_up(),
            Keysym::Page_Down => self.app.page_down(),
            Keysym::Tab => {
                if shift || control || self.app.preedit_active {
                    redraw = false;
                } else {
                    edited = self.app.complete();
                    redraw = edited;
                }
            }
            _ => {
                redraw = false;
                if let Some(text) = typed_text(event.keysym, event.utf8.as_deref(), &self.modifiers)
                {
                    self.app.insert(text);
                    redraw = true;
                    edited = true;
                }
            }
        }

        if redraw {
            if edited || selection != (self.app.caret, self.app.anchor) {
                self.ime_field_edited();
            }
            // A key press restarts the caret's flash.
            self.app.caret_visible = true;
            self.app.caret_at = now;
            self.redraw();
            if edited {
                self.query_changed();
            }
        }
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
            self.pointer = self.seat_state.get_pointer(qh, &seat).ok();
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
        if capability == Capability::Pointer
            && let Some(pointer) = self.pointer.take()
        {
            pointer.release();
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
        _pointer: &wl_pointer::WlPointer,
        events: &[PointerEvent],
    ) {
        let now = Instant::now();
        let mut redraw = false;

        for event in events {
            if self.layer.is_none() {
                return;
            }
            let inside_card = {
                let card = self
                    .app
                    .layout()
                    .card_rect(self.app.surface, self.app.card_height());
                let (x, y) = (event.position.0 as f32, event.position.1 as f32);
                x >= card.x && x <= card.right() && y >= card.y && y <= card.bottom()
            };

            match event.kind {
                PointerEventKind::Enter { .. } | PointerEventKind::Motion { .. } => {
                    if self
                        .app
                        .hover_at(event.position.0 as f32, event.position.1 as f32)
                    {
                        redraw = true;
                    }
                    self.app.pointer_on_card = inside_card;
                }
                PointerEventKind::Leave { .. } => {
                    self.app.pointer_left();
                    self.app.pointer_on_card = false;
                    redraw = true;
                }
                PointerEventKind::Press { button, .. } => {
                    if button != 0x110 {
                        // only BTN_LEFT is a click
                        continue;
                    }
                    if self.app.menu.is_some() {
                        let (first, count) = self
                            .app
                            .menu
                            .as_ref()
                            .map(|menu| (menu.cursor().first, menu.actions().len()))
                            .unwrap_or_default();
                        if let Some(index) = self.app.layout().action_at(
                            self.app.surface,
                            first,
                            count,
                            event.position.0 as f32,
                            event.position.1 as f32,
                        ) {
                            self.app.menu_select(index);
                            self.menu_enter(now);
                            return;
                        }
                        if inside_card {
                            // the panel swallows a press that is not on an action
                            return;
                        }
                        self.dismiss(now);
                        return;
                    }

                    let row = self.app.layout().row_at(
                        self.app.surface,
                        self.app.split(),
                        self.app.cursor.first,
                        self.app.rows.len(),
                        event.position.0 as f32,
                        event.position.1 as f32,
                    );
                    match row {
                        Some(row) => {
                            if let Some(launch) = self.app.click_row(row) {
                                self.launch_row(launch, now);
                            }
                            return;
                        }
                        None if inside_card => {
                            // a press inside the card is swallowed: it must not
                            // reach the backdrop's dismiss
                        }
                        None => {
                            self.dismiss(now);
                            return;
                        }
                    }
                }
                PointerEventKind::Axis { vertical, .. } => {
                    if !self.app.pointer_on_card {
                        continue;
                    }
                    // niri sends both halves of a notch: prefer the
                    // high-resolution one and let the pixel remainder carry.
                    let rows = if vertical.value120 != 0 {
                        vertical.value120 as f32 / 120.0
                    } else if vertical.discrete != 0 {
                        vertical.discrete as f32
                    } else {
                        vertical.absolute as f32 / WHEEL_ROW_PX
                    };
                    let whole = app::whole_rows(&mut self.wheel_accum, rows);
                    if whole != 0 {
                        if self.app.menu.is_some() {
                            self.app.menu_scroll(whole);
                        } else {
                            self.app.scroll(whole);
                        }
                        redraw = true;
                    }
                }
                _ => {}
            }
        }

        if redraw {
            self.redraw();
        }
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
