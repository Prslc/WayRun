use std::sync::Arc;
use std::time::Instant;

use smithay_client_toolkit::dispatch2::Dispatch2;
use smithay_client_toolkit::shell::WaylandSurface;
use wayland_client::backend::ObjectData;
use wayland_client::globals::{BindError, GlobalList};
use wayland_client::{Connection, QueueHandle};
use wayland_protocols::wp::text_input::zv3::client::zwp_text_input_manager_v3::{
    self, ZwpTextInputManagerV3,
};
use wayland_protocols::wp::text_input::zv3::client::zwp_text_input_v3::{
    self, ChangeCause, ContentHint, ContentPurpose, ZwpTextInputV3,
};

use wayrun_ui::render;

use super::Shell;

/// Object data shared by both proxies: every event is routed to the state.
#[derive(Debug)]
pub struct TextInputData;

/// Bind `zwp_text_input_manager_v3`, if the compositor offers it.
pub fn bind(
    globals: &GlobalList,
    qh: &QueueHandle<Shell>,
) -> Result<ZwpTextInputManagerV3, BindError> {
    globals.bind(qh, 1..=1, TextInputData)
}

impl Dispatch2<ZwpTextInputManagerV3, Shell> for TextInputData {
    fn event(
        &self,
        _state: &mut Shell,
        _manager: &ZwpTextInputManagerV3,
        event: zwp_text_input_manager_v3::Event,
        _conn: &Connection,
        _qh: &QueueHandle<Shell>,
    ) {
        // The manager has no events; the match keeps the arm exhaustive if the
        // protocol ever grows one.
        let _ = event;
    }

    /// `get_text_input` creates the per-seat proxy: it must be dispatched as
    /// this same object data type.
    fn event_created_child(_opcode: u16, qh: &QueueHandle<Shell>) -> Arc<dyn ObjectData> {
        qh.make_data::<ZwpTextInputV3, TextInputData>(TextInputData)
    }
}

impl Dispatch2<ZwpTextInputV3, Shell> for TextInputData {
    fn event(
        &self,
        state: &mut Shell,
        _input: &ZwpTextInputV3,
        event: zwp_text_input_v3::Event,
        _conn: &Connection,
        _qh: &QueueHandle<Shell>,
    ) {
        state.ime_event(event);
    }
}

/// The staged `zwp_text_input_v3` state. The protocol is double-buffered, so the
/// events only apply once `done` arrives.
#[derive(Debug, Default)]
pub struct Pending {
    /// `Some(None)` is an explicit clear.
    preedit: Option<Option<String>>,
    commit: Option<String>,
    delete: Option<(u32, u32)>,
}

/// What `done` should do with the drawn preedit.
#[derive(Debug, PartialEq, Eq)]
pub enum PreeditAction {
    /// The IME said nothing about a preedit, so the composition is over and what
    /// is drawn must go.
    Clear,
    /// The IME staged a preedit: `None` is an explicit clear.
    Set(Option<String>),
}

impl Pending {
    pub fn stage_preedit(&mut self, text: Option<String>) {
        self.preedit = Some(text.filter(|text| !text.is_empty()));
    }

    pub fn stage_commit(&mut self, text: Option<String>) {
        self.commit = text.filter(|text| !text.is_empty());
    }

    pub fn stage_delete(&mut self, before: u32, after: u32) {
        self.delete = Some((before, after));
    }

    /// Everything staged since the last `done`, plus what the drawn preedit
    /// should become. Clears the staged state.
    pub fn resolve(&mut self) -> (Option<(u32, u32)>, Option<String>, PreeditAction) {
        let delete = self.delete.take();
        let commit = self.commit.take();
        let preedit = match self.preedit.take() {
            Some(preedit) => PreeditAction::Set(preedit),
            None => PreeditAction::Clear,
        };

        (delete, commit, preedit)
    }

    /// The input left this surface: nothing staged is still meaningful.
    pub fn clear(&mut self) {
        self.preedit = None;
        self.commit = None;
        self.delete = None;
    }
}

/// The content type the launcher asks for: a single normal line.
pub fn content_type() -> (ContentHint, ContentPurpose) {
    (ContentHint::None, ContentPurpose::Normal)
}

const SURROUNDING_LIMIT: usize = 4000;

fn surrounding_text(text: &str, cursor: usize, anchor: usize) -> (&str, i32, i32) {
    let start = cursor.min(anchor);
    let end = cursor.max(anchor);
    let selection = end - start;
    if selection > SURROUNDING_LIMIT {
        // The complete selection cannot fit in a text-input request.
        return ("", 0, 0);
    }
    let spare = SURROUNDING_LIMIT - selection;
    let start = text.ceil_char_boundary(
        start
            .saturating_sub(spare / 2)
            .min(text.len().saturating_sub(SURROUNDING_LIMIT)),
    );
    let end = text.floor_char_boundary(start.saturating_add(SURROUNDING_LIMIT));
    (
        &text[start..end],
        (cursor - start) as i32,
        (anchor - start) as i32,
    )
}

#[derive(Default)]
pub(super) struct TextInputState {
    focused: bool,
    serial: u32,
    updates_deferred: bool,
    surrounding: Option<(String, i32, i32)>,
    cursor_rect: Option<(i32, i32, i32, i32)>,
    cause: Option<ChangeCause>,
}

impl TextInputState {
    fn reset_focus(&mut self, focused: bool) {
        *self = Self {
            focused,
            serial: self.serial,
            ..Self::default()
        };
    }

    fn commit(&mut self, ime: &ZwpTextInputV3) {
        ime.commit();
        self.serial = self.serial.wrapping_add(1);
    }
}

impl Shell {
    fn enable_ime(&mut self) {
        let Some(ime) = self.ime.as_ref() else { return };
        let (hint, purpose) = content_type();
        self.ime_state.reset_focus(true);
        ime.enable();
        ime.set_content_type(hint, purpose);
        self.sync_ime(true);
    }

    pub(super) fn disable_ime(&mut self) {
        if self.ime_state.focused
            && let Some(ime) = self.ime.as_ref()
        {
            ime.disable();
            self.ime_state.commit(ime);
        }
        self.ime_state.reset_focus(false);
    }

    pub(super) fn ime_field_edited(&mut self) {
        self.ime_state.cause = Some(ChangeCause::Other);
    }

    pub(super) fn sync_ime(&mut self, update_cursor: bool) {
        let Some(ime) = self.ime.as_ref() else { return };
        if !self.ime_state.focused || self.ime_state.updates_deferred {
            return;
        }

        let (text, cursor, anchor) = surrounding_text(
            &self.app.query,
            self.app.caret,
            self.app.anchor.unwrap_or(self.app.caret),
        );
        let mut changed = false;
        let previous = self
            .ime_state
            .surrounding
            .as_ref()
            .map(|(text, cursor, anchor)| (text.as_str(), *cursor, *anchor));
        if previous != Some((text, cursor, anchor)) {
            let text = text.to_owned();
            ime.set_text_change_cause(self.ime_state.cause.take().unwrap_or(ChangeCause::Other));
            ime.set_surrounding_text(text.clone(), cursor, anchor);
            self.ime_state.surrounding = Some((text, cursor, anchor));
            changed = true;
        }

        if update_cursor {
            let frame = self.app.frame(Instant::now());
            let (x, y, width, height) = render::caret_rect(&frame, &mut self.text);
            let key = (x / 4, y / 4, width, height);
            if self.ime_state.cursor_rect != Some(key) {
                ime.set_cursor_rectangle(x, y, width, height);
                self.ime_state.cursor_rect = Some(key);
                changed = true;
            }
        }
        if changed {
            self.ime_state.commit(ime);
        }
    }

    pub fn ime_event(&mut self, event: zwp_text_input_v3::Event) {
        if self.ime_log {
            eprintln!("wayrun: ime event {event:?}");
        }

        match event {
            zwp_text_input_v3::Event::Enter { surface } => {
                if self
                    .layer
                    .as_ref()
                    .is_some_and(|layer| layer.wl_surface() == &surface)
                {
                    self.enable_ime();
                }
            }
            zwp_text_input_v3::Event::Leave { .. } => {
                self.ime_state.reset_focus(false);
                self.pending.clear();
                self.app.preedit = None;
                self.app.preedit_active = false;
                self.redraw();
            }
            _ if !self.ime_state.focused => {}
            zwp_text_input_v3::Event::PreeditString {
                text,
                cursor_begin,
                cursor_end,
            } => {
                let _ = (cursor_begin, cursor_end);
                self.pending.stage_preedit(text);
            }
            zwp_text_input_v3::Event::CommitString { text } => {
                self.pending.stage_commit(text);
            }
            zwp_text_input_v3::Event::DeleteSurroundingText {
                before_length,
                after_length,
            } => {
                self.pending.stage_delete(before_length, after_length);
            }
            zwp_text_input_v3::Event::Done { serial } => self.ime_done(serial),
            _ => {}
        }
    }

    /// `done` is the only point at which the staged state may be applied.
    fn ime_done(&mut self, serial: u32) {
        self.ime_state.updates_deferred = serial != self.ime_state.serial;
        let (delete, commit, preedit) = self.pending.resolve();
        let selection = (self.app.caret, self.app.anchor);
        let edited = self.apply_staged(delete, commit);
        if edited || selection != (self.app.caret, self.app.anchor) {
            self.ime_state.cause = Some(ChangeCause::InputMethod);
        }

        match preedit {
            PreeditAction::Set(preedit) => {
                self.app.preedit_active = preedit.is_some();
                self.app.preedit = preedit;
            }
            PreeditAction::Clear => {
                self.app.preedit = None;
                self.app.preedit_active = false;
            }
        }

        // A commit is a query change like any keystroke, or the composition draws
        // characters but never searches; the preedit stays out of `query`.
        if edited {
            self.query_changed();
        }

        if self.ime_log {
            eprintln!(
                "wayrun: ime done -> query={:?} caret={} preedit={:?}",
                self.app.query, self.app.caret, self.app.preedit
            );
        }
        self.redraw();
    }

    /// Apply what `done` staged for the query; whether the query changed.
    fn apply_staged(&mut self, delete: Option<(u32, u32)>, commit: Option<String>) -> bool {
        let query = self.app.query.clone();

        if let Some((before, after)) = delete {
            self.app.delete_surrounding(before, after);
        }
        if let Some(commit) = commit {
            self.app.insert(&commit);
        }

        self.app.query != query
    }
}

#[cfg(test)]
mod tests {
    use super::{Pending, PreeditAction, SURROUNDING_LIMIT, surrounding_text};

    #[test]
    fn surrounding_text_uses_utf8_bytes_and_preserves_selection_direction() {
        assert_eq!(surrounding_text("A你好B", 1, 7), ("A你好B", 1, 7));
        assert_eq!(surrounding_text("A你好B", 7, 1), ("A你好B", 7, 1));
        assert_eq!(surrounding_text("", 0, 0), ("", 0, 0));
    }

    #[test]
    fn long_surrounding_text_keeps_the_complete_selection_on_character_boundaries() {
        let text = "你".repeat(3000);
        let (window, cursor, anchor) = surrounding_text(&text, 4500, 6000);
        assert!(window.len() <= SURROUNDING_LIMIT);
        assert_eq!(&window[cursor as usize..anchor as usize], &text[4500..6000]);
        assert!(cursor > 0 && (anchor as usize) < window.len());

        let (window, cursor, anchor) = surrounding_text(&text, text.len(), text.len());
        assert!(window.len() <= SURROUNDING_LIMIT);
        assert_eq!(cursor as usize, window.len());
        assert_eq!(anchor, cursor);
    }

    #[test]
    fn a_selection_larger_than_the_protocol_limit_sends_empty_context() {
        let text = "你".repeat(3000);
        assert_eq!(surrounding_text(&text, 0, text.len()), ("", 0, 0));
    }

    #[test]
    fn a_bare_done_ends_the_composition() {
        let mut pending = Pending::default();
        assert_eq!(
            pending.resolve(),
            (None, None, PreeditAction::Clear),
            "a done with nothing staged clears the drawn preedit"
        );
    }

    #[test]
    fn an_explicit_empty_preedit_is_a_clear_too() {
        let mut pending = Pending::default();
        pending.stage_preedit(Some(String::new()));
        assert_eq!(pending.resolve().2, PreeditAction::Set(None));
        pending.stage_preedit(None);
        assert_eq!(pending.resolve().2, PreeditAction::Set(None));
    }

    #[test]
    fn a_staged_preedit_replaces_what_is_drawn() {
        let mut pending = Pending::default();
        pending.stage_preedit(Some("你好".into()));
        assert_eq!(pending.resolve().2, PreeditAction::Set(Some("你好".into())));
    }

    #[test]
    fn a_commit_ends_the_composition_as_well() {
        let mut pending = Pending::default();
        pending.stage_commit(Some("你好".into()));
        let (delete, commit, preedit) = pending.resolve();
        assert_eq!(delete, None);
        assert_eq!(commit.as_deref(), Some("你好"));
        assert_eq!(preedit, PreeditAction::Clear);
    }

    #[test]
    fn deleting_surrounding_text_and_a_preedit_stage_together() {
        let mut pending = Pending::default();
        pending.stage_delete(1, 2);
        pending.stage_preedit(Some("a".into()));
        let (delete, commit, preedit) = pending.resolve();
        assert_eq!(delete, Some((1, 2)));
        assert_eq!(commit, None);
        assert_eq!(preedit, PreeditAction::Set(Some("a".into())));
        // and everything is consumed, so a second resolve is a clear
        assert_eq!(pending.resolve().2, PreeditAction::Clear);
    }

    #[test]
    fn leaving_the_surface_drops_what_was_staged() {
        let mut pending = Pending::default();
        pending.stage_preedit(Some("你".into()));
        pending.clear();
        assert_eq!(pending.resolve().2, PreeditAction::Clear);
    }
}
