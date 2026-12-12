mod animation;
mod appearance;
mod complete;
mod cursor;
mod edit;
mod input;
mod menu;
mod row;
#[cfg(test)]
mod test_support;

use std::env;
use std::mem;
use std::time::{Duration, Instant};

use wayrun_core::wire::{IconShape, Preview, ResultItem, TextFormat};
use wayrun_ui::geom::{GAP, Layout, ROW_H, Rect};
use wayrun_ui::icons::IconClip;
use wayrun_ui::present::{Presentation, RowMotion};
use wayrun_ui::view::{
    BackendIssue, Body, FieldView, FooterView, Frame, ListView, PanelView, PreviewView, RowView,
    RowWindow,
};

use self::menu::PanelKey;
use self::row::ResultId;

pub use self::cursor::{Cursor, Hover, PointerStyle, whole_rows};
pub use self::input::{Effect, FieldKey, Input, Navigation};
pub use self::menu::{Menu, MenuEnter, effective_action};
pub use self::row::{Launch, ResultUpdate};

/// The field's caret blink interval.
pub const CARET_BLINK_MS: u64 = 500;
/// Avoid flashing a spinner for local searches.
pub const SEARCH_LOADING_DELAY: Duration = Duration::from_millis(150);
/// Coalesce a fast refresh with the edit that triggered it.
const SEARCH_FRAME_DELAY: Duration = Duration::from_millis(16);

pub enum QueryChange {
    Edit,
    RefreshPanel,
}

#[derive(Debug, PartialEq, Eq)]
pub enum DefaultUpdate {
    Ignored,
    Unconfirmed,
    Refresh,
}

#[derive(Debug, PartialEq, Eq)]
pub enum QueryUpdate {
    Cleared,
    Started,
    Continued,
}

struct PendingSearch {
    id: u64,
    submitted: Instant,
    /// Text at the time Enter was pressed, in case an edit precedes dispatch.
    held_query: Option<String>,
    /// Keystrokes inside one wait share the loading clock.
    started: Instant,
    height: f32,
    /// Only retained during the delay to match motion on a fast refresh.
    previous: Vec<ResultItem>,
}

#[derive(Default)]
enum DefaultWrite {
    #[default]
    Idle,
    Pending(u64),
    Unconfirmed,
}

pub struct State {
    pub query: String,
    /// Caret, as a byte index into `query`, always on a char boundary.
    pub caret: usize,
    /// The fixed end of a keyboard selection; `caret` is the moving end. A
    /// selection exists while the two differ (Ctrl+A, Shift+arrows).
    pub anchor: Option<usize>,
    /// The live IME preedit, drawn at the caret (never inserted into `query`).
    pub preedit: Option<String>,
    pub rows: Vec<ResultItem>,
    pub cursor: Cursor,
    /// A row's layout motion: a new row enters, a reordered one slides to its
    /// place. A row that stayed put is `None` and does not animate.
    pub row_motion: Vec<Option<RowMotion>>,
    /// The open action panel, if any. It takes over the list and the keyboard.
    pub menu: Option<Menu>,
    /// The panel's row and entry, held across the re-emit a panel action sends,
    /// so the panel comes back where the user left it instead of dropping.
    panel_resume: Option<(ResultId, PanelKey)>,
    default_write: DefaultWrite,
    /// The appearance and motion state a frame is drawn from.
    pub presentation: Presentation,
    /// The layer surface's logical size.
    pub surface: (u32, u32),
    /// The integer buffer scale `wl_surface` reports, used when the compositor
    /// offers no fractional scale; it is the ceiling of the exact ratio.
    pub scale: i32,
    /// The exact ratio from `wp_fractional_scale_v1`: the buffer is
    /// `surface × this` and a viewport maps it back, so `scale` is not used.
    pub fractional: Option<f32>,
    pub last_paint: Option<Rect>,
    /// Whether the last frame drew the split view, so entering or leaving it
    /// can retarget the height spring.
    split_drawn: bool,
    /// `WAYRUN_TIMING=1`: the per-frame draw marks and the frame-pacing logs.
    pub timing: bool,
    /// What the pointer is over, if anything.
    pub hovered: Option<Hover>,
    /// The pointer's last position over the surface, so a moving list can
    /// re-derive the hover.
    pointer: Option<(f32, f32)>,
    pointer_on_card: bool,
    wheel_accum: f32,
    /// fcitx can deliver Enter while a preedit is live; Enter over composition
    /// must not launch a row.
    pub preedit_active: bool,
    pub caret_visible: bool,
    pub caret_at: Instant,
    search: Option<PendingSearch>,
    backend_issue: Option<BackendIssue>,
}

pub fn icon_clip(shape: Option<IconShape>) -> IconClip {
    match shape {
        Some(IconShape::Circle) => IconClip::Circle,
        Some(IconShape::Square) | None => IconClip::Square,
    }
}

impl State {
    pub fn new() -> Self {
        let now = Instant::now();
        let reduced_env = env::var_os("WAYRUN_REDUCED_MOTION").is_some();
        let timing = env::var_os("WAYRUN_TIMING").is_some();
        Self {
            query: String::new(),
            caret: 0,
            anchor: None,
            preedit: None,
            rows: Vec::new(),
            cursor: Cursor::default(),
            row_motion: Vec::new(),
            menu: None,
            panel_resume: None,
            default_write: DefaultWrite::Idle,
            presentation: Presentation::new(reduced_env),
            surface: (1920, 1080),
            scale: 1,
            fractional: None,
            last_paint: None,
            split_drawn: false,
            timing,
            hovered: None,
            pointer: None,
            pointer_on_card: false,
            wheel_accum: 0.0,
            preedit_active: false,
            caret_visible: true,
            caret_at: now,
            search: None,
            backend_issue: None,
        }
    }

    /// The geometry input and output share: config overrides with defaults.
    pub fn layout(&self) -> Layout {
        self.presentation.appearance.layout
    }

    /// Whether the list owns the card and the selected row carries a preview.
    pub fn split(&self) -> bool {
        if self.menu.is_some() || !self.presentation.appearance.preview {
            return false;
        }
        self.selected_preview().is_some()
    }

    fn selected_preview(&self) -> Option<&Preview> {
        self.rows.get(self.cursor.selected)?.preview.as_ref()
    }

    /// The split body is always the full window, so only entering or leaving it
    /// changes the card height.
    pub fn sync_split_height(&mut self, now: Instant) {
        let split = self.split();
        if split != self.split_drawn {
            self.split_drawn = split;
            self.retarget_height(now);
        }
    }

    /// The buffer scale to render at: the compositor's fractional ratio when
    /// there is one, else the integer scale.
    pub fn scale_factor(&self) -> f32 {
        self.fractional.unwrap_or(self.scale.max(1) as f32)
    }

    /// Whether the buffers are mapped through a `wp_viewport`: their size is
    /// `surface × scale_factor` and the surface's own buffer scale stays 1.
    pub fn uses_viewport(&self) -> bool {
        self.fractional.is_some()
    }

    /// The card's resting height: panel, pristine field, or the full `max_rows`
    /// window for a split or fixed card. The footer, blur and reflow read it.
    pub fn content_height(&self) -> f32 {
        let layout = self.layout();
        if let Some(search) = &self.search {
            return search.height;
        }
        let pristine = self.rows.is_empty() && self.query.is_empty();
        if layout.fixed_height && !pristine {
            return layout.fixed_h();
        }
        match &self.menu {
            Some(menu) => layout.panel_h(menu.actions().len()),
            None if pristine => layout.empty_h(),
            None if self.split() => layout.content_h(layout.max_rows),
            None => layout.content_h(self.rows.len()),
        }
    }

    /// A cancelled or unsent query has no reply to wait for.
    pub fn clear_search(&mut self, now: Instant) {
        self.backend_issue = None;
        self.default_write = DefaultWrite::Idle;
        self.cancel_panel_resume();
        self.apply_results(Vec::new(), now);
    }

    pub fn query_sent(&mut self, change: QueryChange, id: u64, now: Instant) -> QueryUpdate {
        self.backend_issue = None;
        if self.query.is_empty() {
            self.clear_search(now);
            return QueryUpdate::Cleared;
        }
        self.default_write = DefaultWrite::Idle;
        match change {
            QueryChange::Edit => self.cancel_panel_resume(),
            QueryChange::RefreshPanel => self.keep_panel(),
        }
        if self.search_sent(id, now) {
            QueryUpdate::Started
        } else {
            QueryUpdate::Continued
        }
    }

    /// Note a sent search: the first of a wait starts the loading clock, and a
    /// later keystroke leaves it alone. Returns whether the clock started.
    fn search_sent(&mut self, id: u64, now: Instant) -> bool {
        if let Some(search) = &mut self.search {
            search.id = id;
            search.submitted = now;
            search.held_query = None;
            return false;
        }
        let height = self.card_height();
        self.presentation.snap_to(height, now);
        self.search = Some(PendingSearch {
            id,
            submitted: now,
            held_query: None,
            started: now,
            height,
            previous: mem::take(&mut self.rows),
        });
        self.menu = None;
        self.row_motion.clear();
        self.split_drawn = false;
        self.resync_hover();
        true
    }

    pub fn search_started(&self) -> Option<Instant> {
        self.search.as_ref().map(|search| search.started)
    }

    pub fn search_frame_deadline(&self) -> Option<Instant> {
        let search = self.search.as_ref()?;
        (!search.previous.is_empty()).then_some(search.started + SEARCH_FRAME_DELAY)
    }

    pub fn defer_search_frame(&self, now: Instant) -> bool {
        self.search_frame_deadline()
            .is_some_and(|deadline| now < deadline)
    }

    pub fn show_loading(&mut self, started: Instant, now: Instant) -> bool {
        let layout = self.layout();
        let Some(search) = self
            .search
            .as_mut()
            .filter(|search| search.started == started)
        else {
            return false;
        };
        search.previous = Vec::new();
        search.height = if layout.fixed_height {
            layout.fixed_h()
        } else {
            search.height.max(layout.empty_h() + GAP + ROW_H)
        };
        self.retarget_height(now);
        true
    }

    fn loading_elapsed(&self, now: Instant) -> Option<Duration> {
        now.saturating_duration_since(self.search_started()?)
            .checked_sub(SEARCH_LOADING_DELAY)
    }

    pub fn queue_busy(&mut self, busy: bool) {
        if busy {
            self.backend_issue = Some(BackendIssue::QueueFull);
        } else if self.backend_issue == Some(BackendIssue::QueueFull) {
            self.backend_issue = None;
        }
    }

    /// Zero reports a newly expired search so the shell can cancel it once.
    pub fn poll_search(&mut self, now: Instant, timeout: Duration) -> Option<Duration> {
        let deadline = self.search.as_ref()?.submitted + timeout;
        if deadline <= now {
            self.clear_search(now);
            self.backend_issue = Some(BackendIssue::SearchTimeout);
            return Some(Duration::ZERO);
        }
        Some(deadline - now)
    }

    pub fn card_height(&self) -> f32 {
        self.presentation.card_height()
    }

    /// The frame's complete input: content borrowed from the state, appearance
    /// and motion resolved, so the renderer never reads the state machine.
    pub fn frame(&self, now: Instant) -> Frame<'_> {
        let field = FieldView {
            query: &self.query,
            caret: self.caret,
            selection: self.selection(),
            preedit: self.preedit.as_deref(),
            caret_visible: self.caret_visible,
        };
        let (hovered_row, hovered_action) = match self.hovered {
            Some(Hover::Row(index)) => (Some(index), None),
            Some(Hover::Action(index)) => (None, Some(index)),
            None => (None, None),
        };
        let preview = if self.split() {
            self.selected_preview().map(|preview| match preview {
                Preview::Image { path } => PreviewView::Image { path },
                Preview::Text { text, format } => match format {
                    TextFormat::Plain => PreviewView::Text { text },
                    TextFormat::Markdown => PreviewView::Markdown { text },
                },
            })
        } else {
            None
        };
        let panel_title = self.menu_title();
        let layout = self.presentation.frame_layout(now);
        let body = match &self.menu {
            _ if self.search.is_some() => Body::Loading {
                elapsed: self.loading_elapsed(now).map(|elapsed| {
                    if self.presentation.reduce_motion {
                        Duration::ZERO
                    } else {
                        elapsed
                    }
                }),
            },
            Some(menu) => Body::Panel(PanelView {
                actions: RowWindow::new(menu.actions(), menu.cursor().first, &layout, |action| {
                    RowView {
                        title: &action.title,
                        icon: action.icon.as_deref(),
                        expand: !action.children.is_empty(),
                        ..RowView::default()
                    }
                }),
                selected: menu.cursor().selected,
                hovered: hovered_action,
                marked: menu.marked(self.rows.get(menu.parent)),
            }),
            None => Body::List(ListView {
                rows: RowWindow::new(&self.rows, self.cursor.first, &layout, |row| RowView {
                    title: &row.title,
                    summary: row.summary.as_deref(),
                    icon: row.icon.as_deref(),
                    icon_clip: icon_clip(row.icon_shape),
                    ..RowView::default()
                }),
                motion: &self.row_motion,
                selected: self.cursor.selected,
                hovered: hovered_row,
                preview,
            }),
        };

        let selected_row = self.rows.get(self.cursor.selected);
        let panel = self.menu.is_some();
        let footer = FooterView {
            rows: self.rows.len(),
            action_count: self.menu.as_ref().map_or(0, |menu| menu.actions().len()),
            query_empty: self.query.is_empty(),
            panel,
            backend_issue: self.backend_issue,
            has_actions: selected_row.is_some_and(|row| !row.actions.is_empty()),
            can_default: self.selected_default().is_some(),
            saving_default: self.saving_default(),
            default_unconfirmed: matches!(self.default_write, DefaultWrite::Unconfirmed),
            is_default: self
                .menu
                .as_ref()
                .and_then(Menu::selected_action)
                .is_some_and(|action| action.default),
            effective_label: if panel {
                None
            } else {
                selected_row
                    .and_then(effective_action)
                    .map(|action| action.title.as_str())
            },
            panel_title,
        };

        Frame {
            surface: self.surface,
            scale: self.scale_factor(),
            timing: self.timing,
            layout,
            card_h: self.presentation.card_height(),
            content_h: self.content_height(),
            last_paint: self.last_paint,
            opacity: self.presentation.entrance(now),
            theme: self.presentation.theme,
            surfaces: self.presentation.surfaces,
            font: self.presentation.appearance.font.clone(),
            field,
            body,
            footer,
        }
    }

    pub fn shown(&mut self, now: Instant) {
        self.backend_issue = None;
        self.default_write = DefaultWrite::Idle;
        self.query.clear();
        self.caret = 0;
        self.anchor = None;
        self.preedit = None;
        self.preedit_active = false;
        self.cursor.selected = 0;
        self.menu = None;
        self.hovered = None;
        self.search = None;
        self.presentation.begin_show(now);
        self.presentation.snap_to(self.content_height(), now);
        self.split_drawn = false;
        self.contain();
        self.caret_visible = true;
        self.caret_at = now;
    }

    pub fn hidden(&mut self) {
        self.backend_issue = None;
        self.wheel_accum = 0.0;
        self.pointer_left();
        self.default_write = DefaultWrite::Idle;
        self.search = None;
        self.menu = None;
        // A reply that arrives while hidden must not resurrect the panel.
        self.panel_resume = None;
        // The surface is gone, so nothing is composing on it any more.
        self.preedit = None;
        self.preedit_active = false;
        // A show starts from an empty list: an empty query fetches nothing.
        self.rows = Vec::new();
        self.row_motion.clear();
        self.split_drawn = false;
    }

    /// Keep the selection inside the `max_rows` window, minimally.
    pub fn contain(&mut self) {
        self.cursor.contain(self.rows.len(), self.layout());
        self.resync_hover();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wayrun_core::wire::Action;

    #[test]
    fn compiled_icons_match_the_wire_vocabulary() {
        use wayrun_core::wire::{BUILTIN_FALLBACK, BUILTIN_GLYPHS};
        use wayrun_ui::icons::{FALLBACK_GLYPH, builtin_names};

        let mut compiled: Vec<_> = builtin_names().collect();
        let mut known = BUILTIN_GLYPHS.to_vec();
        compiled.sort_unstable();
        known.sort_unstable();
        assert_eq!(compiled, known);
        assert_eq!(
            BUILTIN_FALLBACK.strip_prefix("builtin:"),
            Some(FALLBACK_GLYPH)
        );
    }

    #[test]
    fn scrolled_rows_borrow_the_visible_text_and_keep_absolute_indices() {
        use crate::app::test_support::item;

        let mut state = State::new();
        state.presentation.appearance.layout.max_rows = 2;
        state.rows = (0..6)
            .map(|i| item(&format!("row-{i}"), Some("detail"), None, Some("icon")))
            .collect();
        state.rows[4].icon_shape = Some(IconShape::Circle);
        state.cursor.selected = 4;
        state.contain();
        let frame = state.frame(Instant::now());
        let Body::List(list) = &frame.body else {
            panic!("expected list")
        };
        let rows: Vec<_> = list.rows.iter().collect();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].0, 3);
        assert_eq!(rows[1].0, list.selected);
        assert_eq!(rows[0].1.icon_clip, IconClip::Square);
        assert_eq!(rows[1].1.icon_clip, IconClip::Circle);
        assert_eq!(rows[1].1.title.as_ptr(), state.rows[4].title.as_ptr());
        assert_eq!(rows[1].1.summary, Some("detail"));
        assert_eq!(rows[1].1.icon, Some("icon"));
    }

    #[test]
    fn the_panel_projects_only_the_current_level() {
        use crate::app::test_support::{file_row, plugin_action, run, submenu};

        let mut state = State::new();
        let action = plugin_action("Details", run("details"), "details", true);
        state.rows = vec![file_row("file:///a", vec![submenu("Group", vec![action])])];
        assert!(state.open_actions());
        let now = Instant::now();
        let Body::Panel(panel) = state.frame(now).body else {
            panic!("expected panel")
        };
        let (_, group) = panel.actions.iter().next().unwrap();
        assert_eq!(group.title, "Group");
        assert!(group.expand);
        assert!(matches!(state.menu_enter(), MenuEnter::Opened));
        let Body::Panel(panel) = state.frame(now).body else {
            panic!("expected submenu")
        };
        let (_, leaf) = panel.actions.iter().next().unwrap();
        assert_eq!(leaf.title, "Details");
        assert!(!leaf.expand);
        assert_eq!(panel.marked, Some(0));
    }

    #[test]
    fn the_fractional_scale_overrides_the_integer_one() {
        let mut state = State::new();
        // what niri reports for a 1.25x output
        state.scale = 2;
        state.surface = (1536, 864);
        assert_eq!(state.scale_factor(), 2.0);
        assert!(!state.uses_viewport());

        state.fractional = Some(1.25);
        assert_eq!(state.scale_factor(), 1.25);
        assert!(state.uses_viewport());
        // the same logical surface asks for 1920 physical pixels through the
        // fractional ratio and 3072 through the integer scale
        assert_eq!((1536.0 * state.scale_factor()).round() as u32, 1920);
        assert_eq!((1536.0 * 2.0) as u32, 3072);
    }

    #[test]
    fn a_fixed_height_card_expands_from_the_pristine_state() {
        use crate::app::test_support::{item, state, with_actions};
        use wayrun_core::wire::{Preview, TextFormat};

        let mut state = state();
        state.presentation.appearance.layout.fixed_height = true;
        let layout = state.layout();
        let fixed = layout.fixed_h();
        let now = Instant::now();
        state.presentation.snap_to(state.content_height(), now);

        assert_eq!(
            state.content_height(),
            layout.empty_h(),
            "the untouched field stays compact"
        );

        state.query = "q".into();
        assert_eq!(state.content_height(), fixed, "a query expands the card");
        state.apply_results(vec![item("one", None, None, None)], now);
        assert_eq!(state.content_height(), fixed, "one result");

        let many: Vec<_> = (0..layout.max_rows + 3)
            .map(|i| item(&format!("row{i}"), None, None, None))
            .collect();
        state.apply_results(many, now);
        assert_eq!(state.content_height(), fixed, "more than max_rows");
        assert_eq!(state.presentation.card_target, fixed, "no retarget");

        state.apply_results(Vec::new(), now);
        assert_eq!(
            state.content_height(),
            fixed,
            "a no-match query keeps the full height"
        );

        let mut row = item("note", None, None, None);
        row.preview = Some(Preview::Text {
            text: "line".into(),
            format: TextFormat::Plain,
        });
        state.apply_results(vec![row], now);
        assert!(state.split());
        assert_eq!(state.content_height(), fixed, "a split preview");
        assert_eq!(
            state.layout().body_h(state.content_height()),
            layout.max_rows as f32 * wayrun_ui::geom::ROW_H
        );

        state.apply_results(
            vec![with_actions(item("a.txt", None, None, None), &["Open"])],
            now,
        );
        assert!(state.open_actions());
        assert_eq!(state.content_height(), fixed, "the action panel");
        assert_eq!(
            state.content_height(),
            state.layout().content_h(layout.max_rows)
        );
    }

    #[test]
    fn a_preview_row_switches_the_card_into_the_split_layout() {
        use crate::app::test_support::{item, state};
        use wayrun_core::wire::Preview;

        let mut state = state();
        let now = Instant::now();
        let mut picture = item(
            "picture",
            None,
            Some(Action::Run {
                cmd: "true".to_string(),
            }),
            None,
        );
        picture.preview = Some(Preview::Image {
            path: "/tmp/p.png".to_string(),
        });
        state.apply_results(vec![picture, item("plain", None, None, None)], now);

        assert!(state.split());
        let split_height = state.layout().content_h(state.layout().max_rows);
        assert_eq!(state.content_height(), split_height);
        assert!(
            split_height > state.layout().content_h(2),
            "a short split uses the full window"
        );
        {
            let frame = state.frame(now);
            match &frame.body {
                Body::List(list) => match &list.preview {
                    Some(PreviewView::Image { path }) => assert_eq!(*path, "/tmp/p.png"),
                    Some(PreviewView::Text { .. } | PreviewView::Markdown { .. }) => {
                        panic!("expected an image preview")
                    }
                    None => panic!("the selected row has a preview"),
                },
                _ => panic!("the list owns the card"),
            }
        }

        state.sync_split_height(now);
        assert_eq!(state.presentation.card_target, split_height);

        state.cursor.selected = 1;
        assert!(!state.split());
        state.sync_split_height(now);
        assert_eq!(state.content_height(), state.layout().content_h(2));
        assert_eq!(state.presentation.card_target, state.layout().content_h(2));
    }

    #[test]
    fn a_text_preview_uses_the_text_column() {
        use crate::app::test_support::{item, state};
        use wayrun_core::wire::Preview;

        let mut state = state();
        let now = Instant::now();
        let mut row = item("note", None, None, None);
        row.preview = Some(Preview::Text {
            text: "first line\nsecond line".to_string(),
            format: TextFormat::Plain,
        });
        state.apply_results(vec![row], now);

        assert!(state.split());
        match &state.frame(now).body {
            Body::List(list) => match &list.preview {
                Some(PreviewView::Text { text }) => {
                    assert_eq!(*text, "first line\nsecond line")
                }
                _ => panic!("the selected row has a text preview"),
            },
            _ => panic!("the list owns the card"),
        }
        assert_eq!(
            state.content_height(),
            state.layout().content_h(state.layout().max_rows)
        );
    }

    #[test]
    fn a_markdown_preview_uses_the_text_column() {
        use crate::app::test_support::{item, state};
        use wayrun_core::wire::Preview;

        let mut state = state();
        let now = Instant::now();
        let mut row = item("note", None, None, None);
        row.preview = Some(Preview::Text {
            text: "# title".to_string(),
            format: TextFormat::Markdown,
        });
        state.apply_results(vec![row], now);

        assert!(state.split());
        match &state.frame(now).body {
            Body::List(list) => match &list.preview {
                Some(PreviewView::Markdown { text }) => assert_eq!(*text, "# title"),
                _ => panic!("the selected row has a markdown preview"),
            },
            _ => panic!("the list owns the card"),
        }
        assert_eq!(
            state.content_height(),
            state.layout().content_h(state.layout().max_rows)
        );
    }

    #[test]
    fn disabling_previews_keeps_the_list_full_width() {
        use crate::app::test_support::{item, state};
        use wayrun_core::wire::Preview;

        let mut state = state();
        state.presentation.appearance.preview = false;
        let now = Instant::now();
        let mut row = item("picture", None, None, None);
        row.preview = Some(Preview::Image {
            path: "/tmp/p.png".to_string(),
        });
        state.apply_results(vec![row], now);

        assert!(!state.split());
        assert_eq!(state.content_height(), state.layout().content_h(1));
    }
}
