use std::time::Instant;

use wayrun_core::wire::{ResultItem, SearchResults};

use super::{Hover, Launch, MenuEnter, ResultUpdate, State, whole_rows};

pub enum Input<'a> {
    Enter {
        shift: bool,
        alt: bool,
    },
    Escape,
    Navigate(Navigation),
    Complete,
    Field(FieldKey<'a>),
    SelectAll,
    Copy {
        cut: bool,
    },
    CutAccepted,
    Paste,
    Pasted(&'a str),
    Composition {
        delete: Option<(u32, u32)>,
        commit: Option<String>,
        preedit: Option<String>,
    },
    Hover(f32, f32),
    Leave,
    Click(f32, f32),
    Wheel(f32),
    Results {
        payload: SearchResults<Vec<ResultItem>>,
        final_payload: bool,
    },
}

pub enum Navigation {
    Up,
    Down,
    PageUp,
    PageDown,
}

pub enum FieldKey<'a> {
    Text(&'a str),
    Backspace,
    Delete,
    Home { extend: bool },
    End { extend: bool },
    Left { extend: bool },
    Right { extend: bool },
    Unhandled,
}

#[derive(Debug, PartialEq)]
pub enum Effect {
    None,
    Redraw,
    FieldChanged {
        edited: bool,
        from_ime: bool,
    },
    ReadClipboard,
    Copy {
        text: String,
        cut: bool,
    },
    SaveDefault {
        scope: String,
        action_id: Option<String>,
    },
    Launch(Launch),
    Dismiss,
    ResultsApplied,
}

pub struct Update {
    pub effect: Effect,
    pub panel_changed: bool,
}

impl State {
    pub fn update(&mut self, input: Input<'_>, now: Instant) -> Update {
        let results = matches!(input, Input::Results { .. });
        let depth = self.menu.as_ref().map(|menu| menu.levels.len());
        let effect = self.handle_input(input, now);
        let panel_changed = depth != self.menu.as_ref().map(|menu| menu.levels.len());
        if panel_changed && !results {
            self.retarget_height(now);
            self.resync_hover();
        }
        Update {
            effect,
            panel_changed,
        }
    }

    fn handle_input(&mut self, input: Input<'_>, now: Instant) -> Effect {
        match input {
            Input::Enter { shift, alt } => self.enter(shift, alt),
            Input::Escape if self.menu.is_some() => {
                self.menu_back();
                Effect::Redraw
            }
            Input::Escape => Effect::Dismiss,
            Input::Navigate(direction) => self.navigate(direction, now),
            Input::Complete => {
                if self.menu.is_some() || self.preedit_active || !self.complete() {
                    return Effect::None;
                }
                self.restart_caret(now);
                Effect::FieldChanged {
                    edited: true,
                    from_ime: false,
                }
            }
            Input::Field(key) => self.field_key(key, now),
            Input::SelectAll => {
                let before = (self.caret, self.anchor);
                self.select_all();
                self.field_effect(before, false, false)
            }
            Input::Copy { cut } => {
                let Some((start, end)) = self.selection() else {
                    return Effect::None;
                };
                Effect::Copy {
                    text: self.query[start..end].to_owned(),
                    cut,
                }
            }
            Input::CutAccepted => {
                if self.delete_selection() {
                    Effect::FieldChanged {
                        edited: true,
                        from_ime: false,
                    }
                } else {
                    Effect::None
                }
            }
            Input::Paste => Effect::ReadClipboard,
            Input::Pasted(text) => {
                let line = text.replace(char::is_control, " ");
                self.insert(line.trim());
                Effect::FieldChanged {
                    edited: true,
                    from_ime: false,
                }
            }
            Input::Composition {
                delete,
                commit,
                preedit,
            } => self.composition(delete, commit, preedit),
            Input::Hover(x, y) => {
                if self.hover_at(x, y) {
                    Effect::Redraw
                } else {
                    Effect::None
                }
            }
            Input::Leave => {
                self.pointer_left();
                Effect::Redraw
            }
            Input::Wheel(delta) => self.wheel(delta),
            Input::Click(x, y) => self.click(x, y),
            Input::Results {
                payload,
                final_payload,
            } => match self.receive_results(payload, final_payload, now) {
                ResultUpdate::Ignored => Effect::None,
                ResultUpdate::Applied => Effect::ResultsApplied,
                ResultUpdate::Submit(launch) => Effect::Launch(launch),
            },
        }
    }

    fn enter(&mut self, shift: bool, alt: bool) -> Effect {
        if shift {
            if self.menu.is_some() {
                self.close_actions();
            } else {
                self.open_actions();
            }
            return Effect::None;
        }
        if self.menu.is_none() {
            return self.submit_row().map_or(Effect::None, Effect::Launch);
        }
        if alt {
            let Some((scope, action_id)) = self.selected_default() else {
                return Effect::None;
            };
            return Effect::SaveDefault {
                scope: scope.to_owned(),
                action_id: action_id.map(str::to_owned),
            };
        }
        self.activate_action()
    }

    fn activate_action(&mut self) -> Effect {
        match self.menu_enter() {
            MenuEnter::Run(launch) => Effect::Launch(launch),
            MenuEnter::Opened => Effect::Redraw,
            MenuEnter::Nothing => Effect::None,
        }
    }

    fn click(&mut self, x: f32, y: f32) -> Effect {
        match self.hit_at(x, y) {
            Some(Hover::Action(index)) => {
                self.menu_select(index);
                self.activate_action()
            }
            Some(Hover::Row(index)) => self.click_row(index).map_or(Effect::None, Effect::Launch),
            None if self.inside_card(x, y) => Effect::None,
            None => Effect::Dismiss,
        }
    }

    fn wheel(&mut self, delta: f32) -> Effect {
        if !self.pointer_on_card {
            return Effect::None;
        }
        let rows = whole_rows(&mut self.wheel_accum, delta);
        if rows == 0 {
            return Effect::None;
        }
        if self.menu.is_some() {
            self.menu_scroll(rows);
        } else {
            self.scroll(rows);
        }
        Effect::Redraw
    }

    fn navigate(&mut self, direction: Navigation, now: Instant) -> Effect {
        let panel = self.menu.is_some();
        match direction {
            Navigation::Up if panel => self.menu_up(),
            Navigation::Down if panel => self.menu_down(),
            Navigation::PageUp if panel => self.menu_page_up(),
            Navigation::PageDown if panel => self.menu_page_down(),
            Navigation::Up => self.up(),
            Navigation::Down => self.down(),
            Navigation::PageUp => self.page_up(),
            Navigation::PageDown => self.page_down(),
        }
        if !panel {
            self.restart_caret(now);
        }
        Effect::Redraw
    }

    fn restart_caret(&mut self, now: Instant) {
        self.caret_visible = true;
        self.caret_at = now;
    }

    fn field_key(&mut self, key: FieldKey<'_>, now: Instant) -> Effect {
        if self.menu.is_some() {
            self.close_actions();
        }
        let before = (self.caret, self.anchor);
        let len = self.query.len();
        let typed = matches!(key, FieldKey::Text(_));
        match key {
            FieldKey::Text(text) => self.insert(text),
            FieldKey::Backspace => self.backspace(),
            FieldKey::Delete => self.delete(),
            FieldKey::Home { extend: true } => self.extend_home(),
            FieldKey::End { extend: true } => self.extend_end(),
            FieldKey::Left { extend: true } => self.extend_left(),
            FieldKey::Right { extend: true } => self.extend_right(),
            FieldKey::Home { extend: false } => self.home(),
            FieldKey::End { extend: false } => self.end(),
            FieldKey::Left { extend: false } => self.left(),
            FieldKey::Right { extend: false } => self.right(),
            FieldKey::Unhandled => return Effect::None,
        }
        self.restart_caret(now);
        self.field_effect(before, typed || self.query.len() != len, false)
    }

    fn composition(
        &mut self,
        delete: Option<(u32, u32)>,
        commit: Option<String>,
        preedit: Option<String>,
    ) -> Effect {
        let before = (self.caret, self.anchor);
        self.preedit_active = preedit.is_some();
        self.preedit = preedit;
        if delete.is_none() && commit.is_none() {
            return Effect::Redraw;
        }
        let query = self.query.clone();
        if let Some((before, after)) = delete {
            self.delete_surrounding(before, after);
        }
        if let Some(commit) = commit {
            self.insert(&commit);
        }
        self.field_effect(before, self.query != query, true)
    }

    fn field_effect(&self, before: (usize, Option<usize>), edited: bool, from_ime: bool) -> Effect {
        if edited || before != (self.caret, self.anchor) {
            Effect::FieldChanged { edited, from_ime }
        } else {
            Effect::Redraw
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::QueryChange;
    use crate::app::test_support::{item, plugin_action, run, state, submenu, with_actions};

    fn enter() -> Input<'static> {
        Input::Enter {
            shift: false,
            alt: false,
        }
    }

    fn panel() -> Input<'static> {
        Input::Enter {
            shift: true,
            alt: false,
        }
    }

    fn results(id: u64, name: &str, final_payload: bool) -> Input<'static> {
        Input::Results {
            payload: SearchResults {
                search_id: id,
                items: vec![item(name, None, Some(run(name)), None)],
            },
            final_payload,
        }
    }

    fn row_center(state: &State, index: usize) -> (f32, f32) {
        let rect = state
            .layout()
            .row_rect(state.surface, false, index, state.cursor.first);
        (rect.x + rect.w / 2.0, rect.center_y())
    }

    #[test]
    fn only_keyboard_enter_can_wait_for_a_new_target() {
        let now = Instant::now();
        for keyboard in [false, true] {
            let mut state = state();
            let rows = ["one", "two", "three"].map(|name| item(name, None, Some(run(name)), None));
            state.apply_results(rows.into(), now);
            state.presentation.snap_to(state.content_height(), now);
            let (x, y) = row_center(&state, 2);
            let edit = state.update(Input::Field(FieldKey::Text("B")), now);
            assert!(matches!(
                edit.effect,
                Effect::FieldChanged { edited: true, .. }
            ));
            state.query_sent(QueryChange::Edit, 2, now);
            let input = if keyboard {
                enter()
            } else {
                Input::Click(x, y)
            };
            assert_eq!(state.update(input, now).effect, Effect::None);
            assert_eq!(
                state.update(results(1, "old", true), now).effect,
                Effect::None
            );
            assert_eq!(
                state.update(results(2, "partial", false), now).effect,
                Effect::None
            );
            let final_effect = state.update(results(2, "B", true), now).effect;
            if keyboard {
                assert_eq!(
                    final_effect,
                    Effect::Launch(Launch {
                        record: Some(run("B")),
                        effective: run("B")
                    })
                );
            } else {
                assert_eq!(final_effect, Effect::ResultsApplied);
            }
            assert_eq!(
                state.update(results(2, "B", true), now).effect,
                Effect::None
            );
        }
    }

    #[test]
    fn pending_or_composing_panels_cannot_submit_stale_commands() {
        let now = Instant::now();
        for pending in [true, false] {
            let mut state = state();
            let row = with_actions(item("a", None, Some(run("a")), None), &["details"]);
            state.apply_results(vec![row], now);
            state.query = "b".into();
            state.presentation.snap_to(state.content_height(), now);
            if pending {
                state.query_sent(QueryChange::Edit, 2, now);
            }
            assert_eq!(state.update(panel(), now).panel_changed, !pending);
            if pending {
                assert!(state.menu.is_none());
                assert_eq!(state.update(Input::Complete, now).effect, Effect::None);
            }
            if !pending {
                state.update(
                    Input::Composition {
                        delete: None,
                        commit: None,
                        preedit: Some("B".into()),
                    },
                    now,
                );
            }
            let (x, y) = row_center(&state, 0);
            if !pending {
                assert_eq!(state.update(enter(), now).effect, Effect::None);
            }
            assert_eq!(state.update(Input::Click(x, y), now).effect, Effect::None);
            if pending {
                assert_eq!(
                    state.update(Input::Click(0.0, 0.0), now).effect,
                    Effect::Dismiss
                );
                assert_eq!(
                    state.update(results(2, "b", true), now).effect,
                    Effect::ResultsApplied
                );
            }
        }
    }

    #[test]
    fn pointer_and_keyboard_share_panel_targets_and_escape_climbs_one_level() {
        let now = Instant::now();
        let mut state = state();
        let mut row = item("a", None, Some(run("a")), None);
        row.actions = vec![submenu(
            "group",
            vec![plugin_action("details", run("details"), "details", false)],
        )];
        state.apply_results(vec![row], now);
        assert!(state.update(panel(), now).panel_changed);
        let (x, y) = row_center(&state, 0);
        assert!(state.update(Input::Click(x, y), now).panel_changed);
        let expected = Effect::Launch(Launch {
            record: Some(run("a")),
            effective: run("details"),
        });
        assert_eq!(state.update(enter(), now).effect, expected);
        assert_eq!(state.update(Input::Click(x, y), now).effect, expected);
        assert!(state.update(Input::Escape, now).panel_changed);
        assert!(state.menu.is_some());
        let edit = state.update(Input::Field(FieldKey::Text("x")), now);
        assert!(edit.panel_changed);
        assert!(matches!(
            edit.effect,
            Effect::FieldChanged { edited: true, .. }
        ));
        assert_eq!(state.query, "x");
        assert_eq!(state.update(Input::Escape, now).effect, Effect::Dismiss);
    }

    #[test]
    fn clipboard_and_ime_batches_produce_one_query_change_per_edit() {
        let now = Instant::now();
        let mut state = state();
        let edit = Effect::FieldChanged {
            edited: true,
            from_ime: false,
        };
        assert_eq!(
            state.update(Input::Paste, now).effect,
            Effect::ReadClipboard
        );
        assert_eq!(state.update(Input::Pasted("  a\nb  "), now).effect, edit);
        assert_eq!(state.query, "a b");
        assert_eq!(
            state.update(Input::SelectAll, now).effect,
            Effect::FieldChanged {
                edited: false,
                from_ime: false
            }
        );
        assert_eq!(
            state.update(Input::Copy { cut: true }, now).effect,
            Effect::Copy {
                text: "a b".into(),
                cut: true
            }
        );
        assert_eq!(state.query, "a b");
        assert_eq!(state.update(Input::CutAccepted, now).effect, edit);
        assert!(state.query.is_empty());
        assert_eq!(state.update(Input::CutAccepted, now).effect, Effect::None);
        state.update(Input::Field(FieldKey::Text("xy")), now);
        let preedit = Input::Composition {
            delete: None,
            commit: None,
            preedit: Some("z".into()),
        };
        assert_eq!(state.update(preedit, now).effect, Effect::Redraw);
        assert_eq!(state.query, "xy");
        assert_eq!(state.update(enter(), now).effect, Effect::None);
        let commit = Input::Composition {
            delete: Some((1, 0)),
            commit: Some("z".into()),
            preedit: None,
        };
        assert_eq!(
            state.update(commit, now).effect,
            Effect::FieldChanged {
                edited: true,
                from_ime: true
            }
        );
        assert_eq!(state.query, "xz");
        assert!(!state.preedit_active);
    }

    #[test]
    fn navigation_and_fractional_wheel_input_do_not_search() {
        let now = Instant::now();
        let mut state = state();
        state.apply_results(
            vec![item("a", None, None, None), item("b", None, None, None)],
            now,
        );
        assert_eq!(
            state.update(Input::Navigate(Navigation::Down), now).effect,
            Effect::Redraw
        );
        assert_eq!(state.cursor.selected, 1);
        let field = state.layout().field_rect(state.surface);
        let hover = || Input::Hover(field.x + 1.0, field.center_y());
        state.update(hover(), now);
        assert_eq!(state.update(Input::Wheel(-0.6), now).effect, Effect::None);
        assert_eq!(state.update(Input::Wheel(-0.6), now).effect, Effect::Redraw);
        assert_eq!(state.cursor.selected, 0);
        state.hidden();
        state.shown(now);
        state.update(hover(), now);
        assert_eq!(state.update(Input::Wheel(-0.9), now).effect, Effect::None);
        assert_eq!(
            state.update(Input::Click(0.0, 0.0), now).effect,
            Effect::Dismiss
        );
    }
}
