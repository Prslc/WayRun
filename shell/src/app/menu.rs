use wayrun_core::wire::{ActionItem, ResultItem};

use super::cursor::Cursor;
use super::{DefaultUpdate, DefaultWrite, Launch, ResultId, State};

/// The action panel (Wox-style) opened with Shift+Enter over the selected row,
/// `levels` stacking each open group over the one that opened it.
pub struct Menu {
    pub parent: usize,
    pub levels: Vec<MenuLevel>,
}

/// One panel level: the row's actions at the root, a group's children below it.
pub struct MenuLevel {
    /// The title line; the root leaves it to the row's title.
    pub title: Option<String>,
    pub actions: Vec<ActionItem>,
    pub cursor: Cursor,
}

impl Menu {
    /// The level the panel draws.
    fn current(&self) -> Option<&MenuLevel> {
        self.levels.last()
    }

    /// The entries the panel draws, at its current depth.
    pub fn actions(&self) -> &[ActionItem] {
        self.current().map_or(&[], |level| &level.actions)
    }

    /// The current level's window.
    pub fn cursor(&self) -> Cursor {
        self.current()
            .map_or_else(Cursor::default, |level| level.cursor)
    }

    /// The current level's own title, when it has one.
    pub fn title(&self) -> Option<&str> {
        self.current()?.title.as_deref()
    }

    /// The action the panel would run.
    pub fn selected_action(&self) -> Option<&ActionItem> {
        let level = self.current()?;
        level.actions.get(level.cursor.selected)
    }

    /// The entry the current level dots.
    pub fn marked(&self, row: Option<&ResultItem>) -> Option<usize> {
        let level = self.current()?;
        if self.levels.len() > 1 {
            return level
                .actions
                .iter()
                .position(|action| action.default && action.action.is_some());
        }
        row.and_then(marked_entry)
    }
}

/// What Enter in the panel did.
pub enum MenuEnter {
    /// Run this entry's command.
    Run(Launch),
    /// Step into the highlighted group.
    Opened,
    /// Nothing was selected.
    Nothing,
}

/// Action ids are local to a default scope. Only the row command needs no id.
pub(super) enum PanelKey {
    Scoped { scope: String, id: String },
    Primary,
}

impl PanelKey {
    fn of(row: &ResultItem, action: &ActionItem) -> Option<Self> {
        match &action.id {
            Some(id) => Some(Self::Scoped {
                scope: action.plugin.clone()?,
                id: id.clone(),
            }),
            None => is_row_command(row, action).then_some(Self::Primary),
        }
    }

    fn matches(&self, row: &ResultItem, action: &ActionItem) -> bool {
        match self {
            Self::Scoped { scope, id } => {
                action.plugin.as_ref() == Some(scope) && action.id.as_ref() == Some(id)
            }
            Self::Primary => action.id.is_none() && is_row_command(row, action),
        }
    }
}

/// Whether a panel entry runs the row's own command: the core's leading "Open"
/// entry and nothing else.
pub(super) fn is_row_command(row: &ResultItem, action: &ActionItem) -> bool {
    action.action.is_some() && row.on_click.as_ref() == action.action.as_ref()
}

/// The remembered default anywhere in the panel tree; a submenu entry can be
/// the row's default, so the root alone is not enough.
pub(super) fn default_entry(actions: &[ActionItem]) -> Option<&ActionItem> {
    for action in actions {
        if action.default && action.action.is_some() {
            return Some(action);
        }
        if let Some(found) = default_entry(&action.children) {
            return Some(found);
        }
    }
    None
}

/// The entry the panel dots at its root: the remembered default, else the row's
/// own command while nothing anywhere is remembered.
pub fn marked_entry(row: &ResultItem) -> Option<usize> {
    if let Some(index) = row
        .actions
        .iter()
        .position(|action| action.default && action.action.is_some())
    {
        return Some(index);
    }
    if default_entry(&row.actions).is_some() {
        return None;
    }
    row.actions
        .iter()
        .position(|action| is_row_command(row, action))
}

/// The action a row's `Enter` runs instead of the row's own command, which only
/// a remembered default changes.
pub fn effective_action(row: &ResultItem) -> Option<&ActionItem> {
    let action = default_entry(&row.actions)?;
    (row.on_click.as_ref() != action.action.as_ref()).then_some(action)
}

/// The index per level from the root to the entry a panel key names.
fn key_path(row: &ResultItem, actions: &[ActionItem], key: &PanelKey) -> Option<Vec<usize>> {
    for (index, action) in actions.iter().enumerate() {
        if action.children.is_empty() {
            if action.action.is_some() && key.matches(row, action) {
                return Some(vec![index]);
            }
        } else if let Some(mut rest) = key_path(row, &action.children, key) {
            rest.insert(0, index);
            return Some(rest);
        }
    }
    None
}

impl State {
    /// Open the selected row's action panel; whether it had one to open.
    pub fn open_actions(&mut self) -> bool {
        if self.preedit_active {
            return false;
        }
        // Shift+Enter replaces a held Enter even if this row has no actions.
        self.cancel_held_submit();
        let Some(row) = self.rows.get(self.cursor.selected) else {
            return false;
        };
        if row.actions.is_empty() {
            return false;
        }
        self.menu = Some(Menu {
            parent: self.cursor.selected,
            levels: vec![MenuLevel {
                title: None,
                actions: row.actions.clone(),
                cursor: Cursor::default(),
            }],
        });
        true
    }

    /// An explicit close also cancels a resume waiting for the final payload.
    pub fn close_actions(&mut self) -> bool {
        self.cancel_panel_resume();
        self.menu.take().is_some()
    }

    /// Remember the panel's row and highlighted entry, so the re-emit the action
    /// is about to trigger brings the panel back instead of dropping it.
    pub(super) fn keep_panel(&mut self) {
        self.panel_resume = self.menu.as_ref().and_then(|menu| {
            let row = self.rows.get(menu.parent)?;
            let id = ResultId::for_panel(row)?;
            id.unique_panel_index(&self.rows)?;
            Some((id, PanelKey::of(row, menu.selected_action()?)?))
        });
    }

    /// Drop a pending resume: an edit or a dismissal means the panel must not
    /// come back when the reply it asked for finally lands.
    pub(super) fn cancel_panel_resume(&mut self) {
        self.panel_resume = None;
    }

    /// Put the panel back on the row `row_key` names with `key` highlighted and
    /// its group reopened; an entry that did not survive leaves it closed.
    pub(super) fn resume_panel(&mut self, row_key: &ResultId, key: &PanelKey) {
        let Some(index) = row_key.unique_panel_index(&self.rows) else {
            return;
        };
        self.cursor.selected = index;
        let Some(row) = self.rows.get(index) else {
            return;
        };
        let Some(path) = key_path(row, &row.actions, key) else {
            return;
        };
        let mut levels = vec![MenuLevel {
            title: None,
            actions: row.actions.clone(),
            cursor: Cursor::default(),
        }];
        for depth in 1..path.len() {
            let (title, actions) = {
                let Some(entry) = levels
                    .last()
                    .and_then(|level| level.actions.get(path[depth - 1]))
                else {
                    return;
                };
                (entry.title.clone(), entry.children.clone())
            };
            levels.push(MenuLevel {
                title: Some(title),
                actions,
                cursor: Cursor::default(),
            });
        }
        for (level, selected) in levels.iter_mut().zip(&path) {
            level.cursor.selected = *selected;
        }
        self.menu = Some(Menu {
            parent: index,
            levels,
        });
        self.menu_contain();
    }

    #[cfg(test)]
    fn selected_action(&self) -> Option<ActionItem> {
        self.menu.as_ref().and_then(Menu::selected_action).cloned()
    }

    /// What `Alt+Enter` would remember for the panel's selection, or `None` if it
    /// cannot be a default: a scope and action id; a `None` id clears the scope.
    pub fn selected_default(&self) -> Option<(&str, Option<&str>)> {
        if self.saving_default() || self.search.is_some() {
            return None;
        }
        let menu = self.menu.as_ref()?;
        let action = menu.selected_action()?;
        // A group opens a level instead of running, so it cannot be a default.
        action.action.as_ref()?;
        let plugin = action.plugin.as_deref();
        if action.default {
            return Some((plugin?, None));
        }
        let row = self.rows.get(menu.parent)?;
        // The row's own command is the implicit default, so picking it under any
        // title drops what the row remembered — whichever plugin's scope did.
        if is_row_command(row, action) {
            return default_entry(&row.actions)
                .and_then(|action| action.plugin.as_deref())
                .or(plugin)
                .map(|scope| (scope, None));
        }
        plugin
            .zip(action.id.as_deref())
            .map(|(scope, id)| (scope, Some(id)))
    }

    pub(super) fn saving_default(&self) -> bool {
        matches!(self.default_write, DefaultWrite::Pending(_))
    }

    pub fn default_sent(&mut self, request: Option<u64>) {
        self.default_write = match request {
            Some(id) => DefaultWrite::Pending(id),
            None => DefaultWrite::Unconfirmed,
        };
    }

    /// Only the current query may refresh in response to a saved default.
    pub fn finish_default(&mut self, id: u64, saved: bool) -> DefaultUpdate {
        if !matches!(self.default_write, DefaultWrite::Pending(pending) if pending == id) {
            return DefaultUpdate::Ignored;
        }
        if saved {
            self.default_write = DefaultWrite::Idle;
            DefaultUpdate::Refresh
        } else {
            self.default_write = DefaultWrite::Unconfirmed;
            DefaultUpdate::Unconfirmed
        }
    }

    /// The panel's title: the row's title at the root, a group's title inside.
    pub fn menu_title(&self) -> Option<&str> {
        let menu = self.menu.as_ref()?;
        menu.title()
            .or_else(|| self.rows.get(menu.parent).map(|row| row.title.as_str()))
    }

    /// Enter in the panel: step into the highlighted group, or hand back the
    /// command to run.
    pub fn menu_enter(&mut self) -> MenuEnter {
        let Some(menu) = self.menu.as_mut() else {
            return MenuEnter::Nothing;
        };
        let Some(entry) = menu.selected_action() else {
            return MenuEnter::Nothing;
        };
        if entry.children.is_empty() {
            if self.search.is_some() || self.preedit_active {
                return MenuEnter::Nothing;
            }
            let (Some(row), Some(command)) = (self.rows.get(menu.parent), entry.action.as_ref())
            else {
                return MenuEnter::Nothing;
            };
            return MenuEnter::Run(Launch::new(row, command));
        }
        let next = MenuLevel {
            title: Some(entry.title.clone()),
            actions: entry.children.clone(),
            cursor: Cursor::default(),
        };
        menu.levels.push(next);
        self.menu_contain();
        MenuEnter::Opened
    }

    /// Escape returns to the parent level or closes the root panel.
    pub fn menu_back(&mut self) -> bool {
        let Some(menu) = &mut self.menu else {
            return false;
        };
        if menu.levels.len() <= 1 {
            return self.close_actions();
        }
        menu.levels.pop();
        self.menu_contain();
        true
    }

    /// Move the panel's selection to an entry the pointer hit.
    pub fn menu_select(&mut self, index: usize) {
        let level = self.menu.as_mut().and_then(|menu| menu.levels.last_mut());
        if let Some(level) = level {
            level.cursor.selected = index;
        }
    }

    pub fn menu_up(&mut self) {
        if let Some(level) = self.menu.as_mut().and_then(|menu| menu.levels.last_mut()) {
            level.cursor.up();
        }
        self.menu_contain();
    }

    pub fn menu_down(&mut self) {
        if let Some(level) = self.menu.as_mut().and_then(|menu| menu.levels.last_mut()) {
            level.cursor.down(level.actions.len());
        }
        self.menu_contain();
    }

    /// The wheel moves the panel's selection, like the arrows.
    pub fn menu_scroll(&mut self, rows: i32) {
        let Some(level) = self.menu.as_mut().and_then(|menu| menu.levels.last_mut()) else {
            return;
        };
        if level.actions.is_empty() || rows == 0 {
            return;
        }
        level.cursor.scroll(rows, level.actions.len());
        self.menu_contain();
    }

    pub fn menu_page_up(&mut self) {
        let page = self.layout().max_rows;
        if let Some(level) = self.menu.as_mut().and_then(|menu| menu.levels.last_mut()) {
            level.cursor.page_up(page);
        }
        self.menu_contain();
    }

    pub fn menu_page_down(&mut self) {
        let page = self.layout().max_rows;
        if let Some(level) = self.menu.as_mut().and_then(|menu| menu.levels.last_mut()) {
            level.cursor.page_down(level.actions.len(), page);
        }
        self.menu_contain();
    }

    fn menu_contain(&mut self) {
        let layout = self.layout();
        if let Some(level) = self.menu.as_mut().and_then(|menu| menu.levels.last_mut()) {
            level.cursor.contain(level.actions.len(), layout);
        }
        self.resync_hover();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::test_support::{
        file_row, item, plugin_action, run, state, submenu, with_actions,
    };
    use crate::app::{QueryChange, QueryUpdate, ResultUpdate};
    use std::time::Instant;
    use wayrun_core::wire::{Action, SearchResults};

    #[test]
    fn the_rows_own_command_clears_a_remembered_default() {
        let mut state = state();
        let uri = "file:///tmp/a.txt";
        let execute =
            |title: &str, command: Action, id: Option<&str>, plugin: Option<&str>| ActionItem {
                title: title.to_string(),
                action: Some(command),
                children: Vec::new(),
                icon: None,
                id: id.map(str::to_string),
                plugin: plugin.map(str::to_string),
                default: false,
            };
        let mut row = item(
            "a.txt",
            None,
            Some(Action::Open {
                uri: uri.to_string(),
            }),
            None,
        );
        let mut terminal = execute(
            "Open in terminal",
            Action::Terminal {
                uri: uri.to_string(),
            },
            Some("terminal"),
            Some("file-search"),
        );
        terminal.default = true;
        row.actions = vec![
            execute(
                "Open",
                Action::Open {
                    uri: uri.to_string(),
                },
                None,
                Some("file-search"),
            ),
            execute(
                "Copy path",
                Action::Run {
                    cmd: "true".to_string(),
                },
                Some("copy_path"),
                Some("file-search"),
            ),
            terminal,
        ];
        state.apply_results(vec![row], Instant::now());
        assert!(state.open_actions());

        fn remember(state: &mut State, selected: usize) -> Option<(String, Option<String>)> {
            state.menu_select(selected);
            state
                .selected_default()
                .map(|(plugin, id)| (plugin.to_string(), id.map(str::to_string)))
        }
        // the row's own command is the implicit default: picking it clears the
        // scope, so a row can always go back to opening normally
        assert_eq!(
            remember(&mut state, 0),
            Some(("file-search".to_string(), None))
        );
        // a plugin action is remembered by id, and re-picking it clears it
        assert_eq!(
            remember(&mut state, 1),
            Some(("file-search".to_string(), Some("copy_path".to_string())))
        );
        assert_eq!(
            remember(&mut state, 2),
            Some(("file-search".to_string(), None))
        );
    }

    #[test]
    fn an_action_equal_to_the_row_command_clears_instead_of_remembering() {
        let mut state = state();
        let copy = Action::Copy {
            text: "name".to_string(),
        };
        let mut row = item("name", None, Some(copy.clone()), None);
        row.actions = vec![ActionItem {
            title: "Copy name".to_string(),
            action: Some(copy),
            children: Vec::new(),
            icon: None,
            id: Some("copy_name".to_string()),
            plugin: Some("icons".to_string()),
            default: false,
        }];
        state.apply_results(vec![row], Instant::now());
        assert!(state.open_actions());

        assert_eq!(
            state.selected_default(),
            Some(("icons", None)),
            "an action that is the row's command takes the default back"
        );
    }

    #[test]
    fn the_panel_opens_over_the_selected_row_and_runs_its_action() {
        let mut state = state();
        let now = Instant::now();
        state.apply_results(
            vec![
                item(
                    "Files",
                    None,
                    Some(Action::Open {
                        uri: "file:///tmp".to_string(),
                    }),
                    None,
                ),
                item(
                    "Firefox",
                    None,
                    Some(Action::Launch {
                        desktop_id: "firefox.desktop".to_string(),
                    }),
                    None,
                ),
            ],
            now,
        );
        state.cursor.selected = 1;
        state.rows[1].actions = vec![plugin_action(
            "Reveal in file manager",
            Action::Reveal {
                uri: "file:///tmp".to_string(),
            },
            "reveal",
            false,
        )];

        assert!(state.open_actions());
        assert_eq!(state.menu_title(), Some("Firefox"));
        assert_eq!(
            state.selected_action().unwrap().title,
            "Reveal in file manager"
        );
        // the panel is as tall as a one-row list
        assert_eq!(state.content_height(), state.layout().content_h(1));

        state.menu = None;
        assert!(state.menu.is_none());
        assert_eq!(state.content_height(), state.layout().content_h(2));
    }

    #[test]
    fn a_row_without_actions_has_no_panel() {
        let mut state = state();
        state.apply_results(
            vec![item(
                "Files",
                None,
                Some(Action::Open {
                    uri: "file:///tmp".to_string(),
                }),
                None,
            )],
            Instant::now(),
        );
        assert!(!state.open_actions());
        assert!(state.menu.is_none());
    }

    #[test]
    fn a_new_payload_closes_the_panel() {
        let mut state = state();
        let now = Instant::now();
        state.apply_results(
            vec![with_actions(
                item("a", None, Some(run("a")), None),
                &["Reveal in file manager"],
            )],
            now,
        );
        assert!(state.open_actions());

        state.apply_results(vec![item("b", None, Some(run("b")), None)], now);
        assert!(state.menu.is_none(), "a new list invalidates the panel");
    }

    #[test]
    fn the_panel_dots_the_entry_enter_runs() {
        let uri = "file:///tmp/a.txt";
        let open = ActionItem {
            title: "Open".to_string(),
            action: Some(Action::Open {
                uri: uri.to_string(),
            }),
            children: Vec::new(),
            icon: None,
            id: None,
            plugin: Some("file-search".to_string()),
            default: false,
        };
        let reveal = plugin_action(
            "Reveal in file manager",
            Action::Reveal {
                uri: uri.to_string(),
            },
            "reveal",
            false,
        );
        let terminal = |default| {
            plugin_action(
                "Open in terminal",
                Action::Terminal {
                    uri: uri.to_string(),
                },
                "terminal",
                default,
            )
        };

        let mut row = file_row(uri, vec![open.clone(), reveal.clone(), terminal(false)]);
        assert_eq!(
            marked_entry(&row),
            Some(0),
            "no remembered default: the row's own command is what Enter runs"
        );

        row.actions = vec![open, reveal, terminal(true)];
        assert_eq!(
            marked_entry(&row),
            Some(2),
            "the remembered action carries it"
        );
    }

    #[test]
    fn picking_the_row_command_clears_the_scope_that_remembered_it() {
        let mut state = state();
        let uri = "file:///tmp/a.txt";
        let mut row = item(
            "a.txt",
            None,
            Some(Action::Open {
                uri: uri.to_string(),
            }),
            None,
        );
        // A host row: its actions carry the host's scope, and the leading Open
        // entry carries none of its own.
        row.actions = vec![
            ActionItem {
                title: "Open".to_string(),
                action: Some(Action::Open {
                    uri: uri.to_string(),
                }),
                children: Vec::new(),
                icon: None,
                id: None,
                plugin: None,
                default: false,
            },
            ActionItem {
                title: "Mark done".to_string(),
                action: Some(Action::Run {
                    cmd: "done".to_string(),
                }),
                children: Vec::new(),
                icon: None,
                id: Some("done".to_string()),
                plugin: Some("todo".to_string()),
                default: true,
            },
        ];
        state.apply_results(vec![row], Instant::now());
        assert!(state.open_actions());

        assert_eq!(
            state.selected_default(),
            Some(("todo", None)),
            "the scope that remembered the action is the one to clear"
        );
    }

    #[test]
    fn a_failed_write_preserves_the_mark_and_allows_retry() {
        let now = Instant::now();
        for marked in [false, true] {
            let mut state = state();
            state.query = "file".into();
            let entry = plugin_action("Details", run("details"), "details", marked);
            state.apply_results(vec![file_row("file:///a", vec![entry])], now);
            assert!(state.open_actions());
            let expected = ("file-search", (!marked).then_some("details"));
            assert_eq!(state.selected_default(), Some(expected));
            state.default_sent(Some(7));
            assert!(state.frame(now).footer.saving_default);
            assert_eq!(state.selected_default(), None);
            assert_eq!(state.finish_default(6, true), DefaultUpdate::Ignored);
            assert_eq!(state.finish_default(7, false), DefaultUpdate::Unconfirmed);
            assert!(state.frame(now).footer.default_unconfirmed);
            assert_eq!(state.selected_default(), Some(expected));
            assert_eq!(state.selected_action().unwrap().default, marked);
            assert_eq!(state.search_started(), None);
            state.default_sent(None);
            assert!(state.frame(now).footer.default_unconfirmed);
            assert_eq!(state.finish_default(7, true), DefaultUpdate::Ignored);
        }
    }

    #[test]
    fn a_confirmed_write_refreshes_once_and_respects_navigation_and_close() {
        let now = Instant::now();
        let rows = |marked| {
            vec![file_row(
                "file:///a",
                vec![
                    plugin_action("Details", run("details"), "details", marked),
                    plugin_action("Other", run("other"), "other", false),
                ],
            )]
        };
        for closed in [false, true] {
            let mut state = state();
            state.query = "file".into();
            state.apply_results(rows(false), now);
            assert!(state.open_actions());
            state.default_sent(Some(7));
            state.menu_select(1);
            if closed {
                assert!(state.close_actions());
                assert!(state.submit_row().is_none());
                assert!(state.click_row(0).is_none());
            }
            assert_eq!(state.finish_default(7, true), DefaultUpdate::Refresh);
            assert_eq!(state.finish_default(7, true), DefaultUpdate::Ignored);
            state.query_sent(QueryChange::RefreshPanel, 8, now);
            assert_eq!(state.selected_default(), None);
            let payload = SearchResults {
                search_id: 8,
                items: rows(true),
            };
            assert_eq!(
                state.receive_results(payload, true, now),
                ResultUpdate::Applied
            );
            assert!(state.rows[0].actions[0].default);
            if closed {
                assert!(state.menu.is_none());
            } else {
                assert_eq!(state.selected_action().unwrap().title, "Other");
            }
        }
    }

    #[test]
    fn old_write_replies_cannot_refresh_an_edited_or_reopened_query() {
        let now = Instant::now();
        let mut state = state();
        state.query = "same".into();
        state.default_sent(Some(7));
        state.query_sent(QueryChange::Edit, 17, now);
        assert_eq!(state.finish_default(7, true), DefaultUpdate::Ignored);
        assert_eq!(state.search_started(), Some(now));
        state.apply_results(Vec::new(), now);
        state.default_sent(Some(8));
        state.hidden();
        state.shown(now);
        state.query = "same".into();
        state.default_sent(Some(9));
        assert_eq!(state.finish_default(8, false), DefaultUpdate::Ignored);
        assert_eq!(state.finish_default(9, true), DefaultUpdate::Refresh);
    }

    #[test]
    fn a_default_gesture_keeps_the_panel_on_the_entry_it_marked() {
        let now = Instant::now();
        let mut state = state();
        let uri = "file:///tmp/a.txt";
        let reveal = |default| {
            plugin_action(
                "Reveal in file manager",
                Action::Reveal {
                    uri: uri.to_string(),
                },
                "reveal",
                default,
            )
        };
        let terminal = |default| {
            plugin_action(
                "Open in terminal",
                Action::Terminal {
                    uri: uri.to_string(),
                },
                "terminal",
                default,
            )
        };
        state.apply_results(
            vec![file_row(uri, vec![reveal(false), terminal(false)])],
            now,
        );
        assert!(state.open_actions());
        state.menu_select(1);

        // Alt+Enter on "Open in terminal": the reply carries the dot and the
        // panel must land back on that entry, not on the top of the list.
        state.keep_panel();
        state.apply_results(
            vec![file_row(uri, vec![reveal(false), terminal(true)])],
            now,
        );

        let menu = state.menu.as_ref().expect("the panel comes back");
        assert_eq!(menu.cursor().selected, 1);
        assert!(
            menu.actions()[1].default,
            "the highlighted entry is the marked one"
        );
        assert_eq!(state.cursor.selected, 0, "the panel's row is the selection");
    }

    #[test]
    fn panel_resume_follows_the_scoped_action_into_a_submenu() {
        let now = Instant::now();
        let mut state = state();
        let uri = "file:///tmp/a.txt";
        let mut chosen = plugin_action("Details", run("details"), "details", false);
        state.apply_results(vec![file_row(uri, vec![chosen.clone()])], now);
        assert!(state.open_actions());
        state.keep_panel();

        let mut other = plugin_action("Other", run("other"), "details", false);
        other.plugin = Some("other-plugin".into());
        chosen.default = true;
        let mut group = submenu("More", vec![chosen.clone()]);
        group.id = chosen.id.clone();
        state.apply_results(vec![file_row(uri, vec![other, group])], now);
        assert_eq!(state.menu_title(), Some("More"));
        assert_eq!(state.selected_action(), Some(chosen));
    }

    #[test]
    fn panel_resume_does_not_fall_back_to_another_scope_or_the_first_entry() {
        let now = Instant::now();
        let uri = "file:///tmp/a.txt";
        let chosen = plugin_action("Details", run("details"), "details", false);
        for id in ["details", "different"] {
            let mut state = state();
            state.apply_results(vec![file_row(uri, vec![chosen.clone()])], now);
            assert!(state.open_actions());
            state.keep_panel();
            let mut other = plugin_action("Other", run("other"), id, false);
            other.plugin = Some("other-plugin".into());
            state.apply_results(vec![file_row(uri, vec![other])], now);
            assert!(state.menu.is_none());
        }
    }

    #[test]
    fn panel_resume_distinguishes_the_primary_command_from_other_idless_actions() {
        let now = Instant::now();
        let mut state = state();
        let mut row = with_actions(item("File", None, Some(run("open")), None), &["open"]);
        state.apply_results(vec![row.clone()], now);
        assert!(state.open_actions());
        state.keep_panel();
        let mut other = row.actions[0].clone();
        other.action = Some(run("other"));
        row.actions.insert(0, other);
        state.apply_results(vec![row], now);
        assert_eq!(state.selected_action().unwrap().action, Some(run("open")));
    }

    #[test]
    fn an_ambiguous_row_in_either_snapshot_cannot_resume_a_panel() {
        let now = Instant::now();
        let row = |title| {
            let mut row = item(title, None, Some(run("shared")), None);
            row.actions = vec![plugin_action("Details", run("details"), "details", false)];
            row
        };
        let single = vec![row("A")];
        let repeated = vec![row("A"), row("B")];
        for (old, new) in [(&single, &repeated), (&repeated, &single)] {
            let mut state = state();
            state.apply_results(old.clone(), now);
            state.cursor.selected = old.len() - 1;
            assert!(state.open_actions());
            state.keep_panel();
            state.apply_results(new.clone(), now);
            assert!(
                state.menu.is_none(),
                "a shared command cannot identify the row"
            );
        }
    }

    #[test]
    fn a_panel_gesture_on_a_vanished_row_leaves_the_panel_closed() {
        let now = Instant::now();
        let mut state = state();
        let uri = "file:///tmp/a.txt";
        let reveal = || {
            plugin_action(
                "Reveal in file manager",
                Action::Reveal {
                    uri: uri.to_string(),
                },
                "reveal",
                false,
            )
        };
        state.apply_results(vec![file_row(uri, vec![reveal()])], now);
        assert!(state.open_actions());

        state.keep_panel();
        state.apply_results(vec![item("b", None, Some(run("b")), None)], now);
        assert!(state.menu.is_none(), "the panel's row is gone");
    }

    #[test]
    fn opening_actions_cancels_held_enter_unless_preedit_blocks_it() {
        let now = Instant::now();
        for preedit in [false, true] {
            let mut state = state();
            state.query = "file".into();
            let rows = vec![with_actions(
                item("File", None, Some(run("open")), None),
                &["Reveal"],
            )];
            state.apply_results(rows.clone(), now);
            state.search_sent(1, now);
            assert!(state.submit_row().is_none());

            state.preedit_active = preedit;
            assert_eq!(state.open_actions(), !preedit);
            assert_eq!(state.menu.is_some(), !preedit);
            state.preedit_active = false;

            let payload = SearchResults {
                search_id: 1,
                items: rows,
            };
            let update = state.receive_results(payload, true, now);
            if preedit {
                assert!(matches!(update, ResultUpdate::Submit(_)));
            } else {
                assert_eq!(update, ResultUpdate::Applied);
            }
        }
    }

    #[test]
    fn a_resume_dropped_before_the_reply_lands_leaves_the_panel_closed() {
        let now = Instant::now();
        let mut state = state();
        let uri = "file:///tmp/a.txt";
        let reveal = |default| {
            plugin_action(
                "Reveal in file manager",
                Action::Reveal {
                    uri: uri.to_string(),
                },
                "reveal",
                default,
            )
        };
        let row = file_row(uri, vec![reveal(false)]);
        state.apply_results(vec![row.clone()], now);
        assert!(state.open_actions());

        // the row is still there and the payload changed: only the dropped resume keeps
        // the panel closed; a dismissal or an edit must not let a slow reply resurrect it
        state.keep_panel();
        state.hidden();
        state.apply_results(vec![file_row(uri, vec![reveal(true)])], now);
        assert!(state.menu.is_none());

        state.apply_results(vec![row], now);
        assert!(state.open_actions());
        state.keep_panel();
        state.query = "edited".into();
        assert_eq!(
            state.query_sent(QueryChange::Edit, 1, now),
            QueryUpdate::Started
        );
        state.apply_results(vec![file_row(uri, vec![reveal(true)])], now);
        assert!(state.menu.is_none(), "an edit cancels the pending resume");
    }

    #[test]
    fn the_panel_window_follows_the_selection_past_max_rows() {
        let mut state = state();
        let now = Instant::now();
        let actions: Vec<&str> = (0..10).map(|_| "act").collect();
        state.apply_results(
            vec![with_actions(
                item("a", None, Some(run("a")), None),
                &actions,
            )],
            now,
        );
        assert!(state.open_actions());

        let max = state.layout().max_rows;
        state.menu_down();
        state.menu_down();
        state.menu_down();
        state.menu_down();
        state.menu_down();
        assert_eq!(state.menu.as_ref().unwrap().cursor().selected, 5);
        assert_eq!(state.menu.as_ref().unwrap().cursor().first, 5 - max + 1);

        state.menu_page_up();
        assert_eq!(state.menu.as_ref().unwrap().cursor().selected, 5 - max);
    }

    #[test]
    fn the_enter_hint_names_a_default_action_and_keeps_launch_without_one() {
        let now = Instant::now();
        let uri = "file:///tmp/a.txt";
        let mut state = state();
        let mut row = item(
            "a.txt",
            None,
            Some(Action::Open {
                uri: uri.to_string(),
            }),
            None,
        );
        row.actions = vec![ActionItem {
            title: "Open in terminal".into(),
            action: Some(Action::Terminal {
                uri: uri.to_string(),
            }),
            children: Vec::new(),
            icon: None,
            id: Some("terminal".into()),
            plugin: Some("file-search".into()),
            default: true,
        }];
        state.apply_results(vec![row.clone()], now);
        assert_eq!(
            state.frame(now).footer.effective_label,
            Some("Open in terminal")
        );

        // the panel's own Enter runs the highlighted action, so the row hint goes
        assert!(state.open_actions());
        assert_eq!(state.frame(now).footer.effective_label, None);
        state.menu = None;

        // a default that runs the row's own command is not a different outcome
        row.actions[0].action = Some(Action::Open {
            uri: uri.to_string(),
        });
        state.apply_results(vec![row.clone()], now);
        assert_eq!(state.frame(now).footer.effective_label, None);

        row.actions.clear();
        state.apply_results(vec![row], now);
        assert_eq!(state.frame(now).footer.effective_label, None);
    }

    fn open_with(title: &str, desktop_id: &str, uri: &str) -> ActionItem {
        plugin_action(
            title,
            Action::OpenWith {
                desktop_id: desktop_id.to_string(),
                uri: uri.to_string(),
            },
            &format!("open_with:{desktop_id}"),
            false,
        )
    }

    #[test]
    fn a_copy_skips_usage_from_both_the_list_and_the_panel() {
        let mut state = state();
        let copy = Action::Copy {
            text: "path".into(),
        };
        let mut row = item("File", None, Some(run("open")), None);
        row.actions = vec![plugin_action("Copy", copy.clone(), "copy", true)];
        state.apply_results(vec![row], Instant::now());
        let expected = Launch {
            record: None,
            effective: copy,
        };
        assert_eq!(state.submit_row().as_ref(), Some(&expected));
        assert!(state.open_actions());
        assert!(matches!(state.menu_enter(), MenuEnter::Run(launch) if launch == expected));
    }

    #[test]
    fn a_panel_action_without_a_row_command_runs_without_usage() {
        let mut state = state();
        let mut row = item("Info", None, None, None);
        row.actions = vec![plugin_action("Details", run("details"), "details", false)];
        state.apply_results(vec![row], Instant::now());
        assert!(state.submit_row().is_none());
        assert!(state.open_actions());
        let MenuEnter::Run(launch) = state.menu_enter() else {
            panic!("the panel action is executable");
        };
        assert_eq!(launch.record, None);
        assert_eq!(launch.effective, run("details"));
    }

    #[test]
    fn enter_opens_a_group_and_the_footer_names_it() {
        let uri = "file:///tmp/a.txt";
        let mut state = state();
        let now = Instant::now();
        state.apply_results(
            vec![file_row(
                uri,
                vec![
                    plugin_action(
                        "Reveal in file manager",
                        Action::Reveal {
                            uri: uri.to_string(),
                        },
                        "reveal",
                        false,
                    ),
                    submenu(
                        "Open with",
                        vec![
                            open_with("Firefox", "firefox.desktop", uri),
                            open_with("VS Code", "code.desktop", uri),
                        ],
                    ),
                ],
            )],
            now,
        );

        assert!(state.open_actions());
        assert_eq!(state.menu_title(), Some("a.txt"));
        assert_eq!(state.frame(now).footer.panel_title, Some("a.txt"));
        state.menu_select(1);
        assert!(matches!(state.menu_enter(), MenuEnter::Opened));
        assert_eq!(state.menu_title(), Some("Open with"));
        assert_eq!(state.frame(now).footer.panel_title, Some("Open with"));
        assert_eq!(state.content_height(), state.layout().content_h(2));
        assert_eq!(state.selected_action().unwrap().title, "Firefox");

        match state.menu_enter() {
            MenuEnter::Run(launch) => {
                assert_eq!(launch.record, Some(Action::Open { uri: uri.into() }));
                assert_eq!(
                    launch.effective,
                    Action::OpenWith {
                        desktop_id: "firefox.desktop".into(),
                        uri: uri.into(),
                    }
                );
            }
            _ => panic!("a submenu entry runs its command"),
        }

        assert!(state.menu_back(), "escape returns to the row's actions");
        assert_eq!(state.menu_title(), Some("a.txt"));
        assert_eq!(state.frame(now).footer.panel_title, Some("a.txt"));
        assert!(state.menu_back(), "escape closes the root panel");
        assert!(!state.menu_back(), "no panel remains");
        assert_eq!(state.frame(now).footer.panel_title, None);
    }

    #[test]
    fn a_group_is_not_a_defaultable_entry() {
        let uri = "file:///tmp/a.txt";
        let mut state = state();
        state.apply_results(
            vec![file_row(
                uri,
                vec![submenu(
                    "Open with",
                    vec![open_with("Firefox", "firefox.desktop", uri)],
                )],
            )],
            Instant::now(),
        );
        assert!(state.open_actions());
        assert_eq!(
            state.selected_default(),
            None,
            "a group opens a level, so it cannot be what Enter runs"
        );

        state.menu_select(0);
        assert!(matches!(state.menu_enter(), MenuEnter::Opened));
        assert_eq!(
            state.selected_default(),
            Some(("file-search", Some("open_with:firefox.desktop")))
        );
    }

    #[test]
    fn a_nested_default_resumes_into_its_submenu() {
        let now = Instant::now();
        let uri = "file:///tmp/a.txt";
        let group = |default: bool| {
            let mut entry = open_with("Firefox", "firefox.desktop", uri);
            entry.default = default;
            submenu("Open with", vec![entry])
        };
        let mut state = state();
        state.apply_results(vec![file_row(uri, vec![group(false)])], now);
        assert!(state.open_actions());
        state.menu_select(0);
        assert!(matches!(state.menu_enter(), MenuEnter::Opened));

        // Alt+Enter on the handler: the reply carries the dot inside the group,
        // and the panel must come back into that group, not to its root.
        state.keep_panel();
        state.apply_results(vec![file_row(uri, vec![group(true)])], now);

        let row = state.rows.first().unwrap();
        assert_eq!(
            marked_entry(row),
            None,
            "nothing at the root runs the remembered handler"
        );

        let menu = state.menu.as_ref().expect("the panel comes back");
        assert_eq!(menu.levels.len(), 2);
        assert!(menu.title().is_some(), "the submenu keeps its own title");
        assert!(menu.actions()[0].default);
        assert_eq!(menu.cursor().selected, 0);

        state.menu = None;
        assert_eq!(
            state.frame(now).footer.effective_label,
            Some("Firefox"),
            "the footer still names what Enter runs"
        );
    }

    #[test]
    fn an_identical_streaming_final_resumes_the_submenu_unless_the_panel_was_closed() {
        let now = Instant::now();
        let uri = "file:///tmp/a.txt";
        let rows = |default| {
            let mut chosen = open_with("Firefox", "firefox.desktop", uri);
            chosen.default = default;
            let group = submenu(
                "Open with",
                vec![open_with("Editor", "editor.desktop", uri), chosen],
            );
            vec![
                item("other", None, Some(run("other")), None),
                file_row(uri, vec![group]),
            ]
        };

        for closed in [false, true] {
            let mut state = state();
            state.apply_results(rows(false), now);
            state.cursor.selected = 1;
            assert!(state.open_actions());
            assert!(matches!(state.menu_enter(), MenuEnter::Opened));
            state.menu_select(1);
            state.query = "file".into();
            assert_eq!(
                state.query_sent(QueryChange::RefreshPanel, 17, now),
                QueryUpdate::Started
            );

            if closed {
                assert!(state.close_actions());
            }
            let payload = || SearchResults {
                search_id: 17,
                items: rows(true),
            };
            assert_eq!(
                state.receive_results(payload(), false, now),
                ResultUpdate::Applied
            );
            assert!(state.menu.is_none());
            let installed = state.rows.as_ptr();
            assert_eq!(
                state.receive_results(payload(), true, now),
                ResultUpdate::Applied
            );
            assert_eq!(state.rows.as_ptr(), installed);

            if closed {
                assert!(state.menu.is_none());
            } else {
                let menu = state.menu.as_ref().expect("the submenu resumes");
                assert_eq!(menu.title(), Some("Open with"));
                assert_eq!(menu.cursor().selected, 1);
                assert!(menu.actions()[1].default);
                assert_eq!(state.cursor.selected, 1);
            }
        }
    }
}
