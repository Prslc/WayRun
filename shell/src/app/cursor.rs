use wayrun_ui::geom::Layout;

use super::State;

/// What the pointer is over: a list row's tint or an action-panel row's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hover {
    Row(usize),
    Action(usize),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PointerStyle {
    Default,
    Text,
    Clickable,
}

/// The window a list moves through: the highlighted index and the top row of
/// the fixed `max_rows` window; list and panel move theirs by the same rules.
#[derive(Default, Clone, Copy)]
pub struct Cursor {
    pub selected: usize,
    pub first: usize,
}

impl Cursor {
    pub fn up(&mut self) {
        self.selected = self.selected.saturating_sub(1);
    }

    pub fn down(&mut self, len: usize) {
        if self.selected + 1 < len {
            self.selected += 1;
        }
    }

    pub fn page_up(&mut self, page: usize) {
        self.selected = self.selected.saturating_sub(page);
    }

    pub fn page_down(&mut self, len: usize, page: usize) {
        self.selected = (self.selected + page).min(len.saturating_sub(1));
    }

    /// Move by whole rows (the wheel).
    pub fn scroll(&mut self, rows: i32, len: usize) {
        let last = len.saturating_sub(1) as i32;
        self.selected = (self.selected as i32 + rows).clamp(0, last) as usize;
    }

    pub fn contain(&mut self, len: usize, layout: Layout) {
        self.first = layout.contain(self.selected, self.first, len);
    }
}

impl State {
    pub fn pointer_style(&self) -> Option<PointerStyle> {
        let (x, y) = self.pointer?;
        let field = self.layout().field_rect(self.surface);
        if x >= field.x && x < field.right() && y >= field.y && y < field.bottom() {
            return Some(PointerStyle::Text);
        }
        let can_launch = self.search.is_none() && !self.preedit_active;
        let clickable = match self.hit_at(x, y) {
            Some(Hover::Row(index)) => {
                can_launch && !self.saving_default() && self.rows[index].on_click.is_some()
            }
            Some(Hover::Action(index)) => self.menu.as_ref().is_some_and(|menu| {
                let entry = &menu.actions()[index];
                !entry.children.is_empty() || (can_launch && entry.action.is_some())
            }),
            None => false,
        };
        Some(if clickable {
            PointerStyle::Clickable
        } else {
            PointerStyle::Default
        })
    }

    pub(super) fn inside_card(&self, x: f32, y: f32) -> bool {
        let card = self.layout().card_rect(self.surface, self.card_height());
        x >= card.x && x <= card.right() && y >= card.y && y <= card.bottom()
    }

    pub(super) fn hit_at(&self, x: f32, y: f32) -> Option<Hover> {
        let layout = self.layout();
        if let Some(menu) = &self.menu {
            layout
                .action_at(
                    self.surface,
                    menu.cursor().first,
                    menu.actions().len(),
                    x,
                    y,
                )
                .map(Hover::Action)
        } else {
            layout
                .row_at(
                    self.surface,
                    self.split(),
                    self.cursor.first,
                    self.rows.len(),
                    x,
                    y,
                )
                .map(Hover::Row)
        }
    }

    pub fn hover_at(&mut self, x: f32, y: f32) -> bool {
        self.pointer = Some((x, y));
        let previous = self.hovered;
        self.resync_hover();
        previous != self.hovered
    }

    pub fn pointer_left(&mut self) {
        self.pointer = None;
        self.hovered = None;
        self.pointer_on_card = false;
    }

    /// Rows moving under a stationary pointer produce no enter or leave events.
    pub fn resync_hover(&mut self) {
        self.hovered = self.pointer.and_then(|(x, y)| self.hit_at(x, y));
        self.pointer_on_card = self.pointer.is_some_and(|(x, y)| self.inside_card(x, y));
    }

    /// Move the selection by whole rows (the wheel): the highlighted row is what
    /// Enter launches, so the selection moves, not just the window.
    pub fn scroll(&mut self, rows: i32) {
        if self.rows.is_empty() || rows == 0 {
            return;
        }
        self.cursor.scroll(rows, self.rows.len());
        self.contain();
    }

    pub fn up(&mut self) {
        self.cursor.up();
        self.contain();
    }

    pub fn down(&mut self) {
        self.cursor.down(self.rows.len());
        self.contain();
    }

    pub fn page_up(&mut self) {
        self.cursor.page_up(self.layout().max_rows);
        self.contain();
    }

    pub fn page_down(&mut self) {
        self.cursor
            .page_down(self.rows.len(), self.layout().max_rows);
        self.contain();
    }
}

/// Whole rows from a fractional wheel delta, carrying the remainder. One notch
/// arrives as a line and its pixel half, so pixels must not add a second row.
pub fn whole_rows(accum: &mut f32, delta: f32) -> i32 {
    // A reversal starts a new gesture: without this the previous direction's
    // slack would swallow the first notch back.
    if accum.signum() * delta.signum() < 0.0 {
        *accum = 0.0;
    }

    *accum += delta;
    let whole = accum.trunc();
    *accum -= whole;
    whole as i32
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::test_support::{item, run, state};

    #[test]
    fn pointer_tracks_the_field_and_stationary_result_changes() {
        use crate::app::QueryChange;
        use std::time::Instant;

        let mut state = state();
        let now = Instant::now();
        let field = state.layout().field_rect(state.surface);
        let x = field.x + field.w / 2.0;
        assert_eq!(state.pointer_style(), None);
        state.hover_at(x, field.center_y());
        assert_eq!(state.pointer_style(), Some(PointerStyle::Text));
        state.hover_at(0.0, 0.0);
        assert_eq!(state.pointer_style(), Some(PointerStyle::Default));

        let y = state.layout().rows_top(state.surface) + 5.0;
        state.hover_at(x, y);
        state.apply_results(vec![item("Info", None, None, None)], now);
        assert_eq!(state.pointer_style(), Some(PointerStyle::Default));
        state.apply_results(vec![item("Run", None, Some(run("x")), None)], now);
        assert_eq!(state.pointer_style(), Some(PointerStyle::Clickable));
        state.preedit_active = true;
        assert_eq!(state.pointer_style(), Some(PointerStyle::Default));
        state.preedit_active = false;
        state.query = "new".into();
        state.query_sent(QueryChange::Edit, 2, now);
        assert_eq!(state.pointer_style(), Some(PointerStyle::Default));
        state.hidden();
        assert_eq!(state.pointer_style(), None);
    }

    #[test]
    fn the_pointer_follows_groups_and_executable_actions() {
        use crate::app::MenuEnter;
        use crate::app::test_support::{plugin_action, submenu};

        let mut state = state();
        let mut row = item("File", None, Some(run("open")), None);
        let leaf = plugin_action("Show", run("show"), "show", false);
        row.actions = vec![submenu("Group", vec![leaf])];
        state.rows = vec![row];
        assert!(state.open_actions());
        let field = state.layout().field_rect(state.surface);
        state.hover_at(field.x + 10.0, state.layout().rows_top(state.surface) + 5.0);
        assert_eq!(state.pointer_style(), Some(PointerStyle::Clickable));
        assert!(matches!(state.menu_enter(), MenuEnter::Opened));
        assert_eq!(state.pointer_style(), Some(PointerStyle::Clickable));
        state.preedit_active = true;
        assert_eq!(state.pointer_style(), Some(PointerStyle::Default));
    }
    use std::time::Instant;
    use wayrun_core::wire::ResultItem;
    use wayrun_ui::geom;

    #[test]
    fn contain_moves_only_as_far_as_the_selection_needs() {
        let l = Layout::default();
        let max = l.max_rows;
        assert_eq!(l.contain(0, 0, 20), 0);
        assert_eq!(l.contain(max - 1, 0, 20), 0);
        // stepping past the window scrolls by exactly one row
        assert_eq!(l.contain(max, 0, 20), 1);
        assert_eq!(l.contain(max + 1, 1, 20), 2);
        // moving up *inside* the window keeps it put
        assert_eq!(l.contain(3, 1, 20), 1);
        // leaving it upwards follows the selection
        assert_eq!(l.contain(0, 3, 20), 0);
        // the window never runs past the last row
        assert_eq!(l.contain(19, 0, 20), 15);
        assert_eq!(l.contain(19, 17, 20), 15);
        // a list shorter than the window cannot scroll
        assert_eq!(l.contain(0, 5, 3), 0);
        assert_eq!(l.contain(2, 5, 3), 0);
    }

    #[test]
    fn a_wheel_notch_moves_exactly_one_row() {
        // the line delta and its pixel twin both arrive for one notch
        let mut accum = 0.0;
        assert_eq!(whole_rows(&mut accum, 1.0), 1);
        assert_eq!(whole_rows(&mut accum, -2.0 / 64.0), 0);
        // a trackpad accumulates pixels into whole rows
        let mut accum = 0.0;
        assert_eq!(whole_rows(&mut accum, 0.5), 0);
        assert_eq!(whole_rows(&mut accum, 0.5), 1);
        // a reversal drops the previous gesture's slack
        let mut accum = -1.0;
        assert_eq!(whole_rows(&mut accum, 0.5), 0);
        assert_eq!(whole_rows(&mut accum, 1.0), 1);
    }

    #[test]
    fn a_moving_list_keeps_the_hover_on_the_row_under_the_pointer() {
        let mut state = state();
        let items: Vec<ResultItem> = (0..20)
            .map(|i| item(&format!("row {i}"), None, Some(run("x")), None))
            .collect();
        state.apply_results(items, Instant::now());

        // the pointer sits on the second visible row
        let layout = state.layout();
        let x = layout.card_x(state.surface) + 10.0;
        let y = layout.rows_top(state.surface) + geom::ROW_H + 1.0;
        assert!(state.hover_at(x, y));
        assert_eq!(state.hovered, Some(Hover::Row(1)));

        // a page turn draws different rows under the same pointer: the hover has
        // to follow the row now under it, which is one further down the list
        state.cursor.selected = layout.max_rows;
        state.contain();
        assert_eq!(state.cursor.first, 1);
        assert_eq!(state.hovered, Some(Hover::Row(2)));

        state.pointer_left();
        assert_eq!(state.hovered, None);
    }
}
