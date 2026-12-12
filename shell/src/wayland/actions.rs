use std::time::Instant;

use calloop::timer::{TimeoutAction, Timer};

use crate::app;
use wayrun_core::wire::Action;

use super::Shell;

impl Shell {
    /// All editing paths (typing, paste, IME) start a new search.
    pub(super) fn query_changed(&mut self) {
        self.send_query(app::QueryChange::Edit);
    }

    fn send_query(&mut self, change: app::QueryChange) {
        self.icons.discard_queued();
        let now = Instant::now();
        let Some(search_id) = self.backend.search(&self.app.query) else {
            self.app.clear_search(now);
            self.redraw();
            return;
        };
        match self.app.query_sent(change, search_id, now) {
            app::QueryUpdate::Cleared => self.redraw(),
            app::QueryUpdate::Continued => {}
            app::QueryUpdate::Started => {
                let _ = self.loop_handle.insert_source(
                    Timer::from_duration(app::SEARCH_LOADING_DELAY),
                    move |_, _, state: &mut Shell| {
                        if state.app.search_started() == Some(now) {
                            state.redraw();
                        }
                        TimeoutAction::Drop
                    },
                );
            }
        }
    }

    /// Usage recording first, then exactly one command line to the core.
    pub(super) fn launch_row(&mut self, launch: app::Launch, now: Instant) {
        if let Some(target) = &launch.record {
            self.backend.record(target);
        }
        if self.backend.command(&launch.effective, now) {
            self.dismiss(now);
        }
    }

    pub(super) fn open_panel(&mut self, now: Instant) {
        if self.app.open_actions() {
            self.retarget_panel(now);
        }
    }

    pub(super) fn close_panel(&mut self, now: Instant) {
        if self.app.close_actions() {
            self.retarget_panel(now);
        }
    }

    /// Enter in the panel: run the highlighted command, or step into its group.
    pub(super) fn menu_enter(&mut self, now: Instant) {
        match self.app.menu_enter() {
            app::MenuEnter::Run(launch) => self.launch_row(launch, now),
            app::MenuEnter::Opened => self.retarget_panel(now),
            app::MenuEnter::Nothing => {}
        }
    }

    /// The card's body changed shape: the band below the current card edge
    /// belongs to the backdrop during the reflow.
    pub(super) fn retarget_panel(&mut self, now: Instant) {
        self.app.retarget_height(now);
        self.app.resync_hover();
        self.needs_full = true;
        self.redraw();
    }

    /// Alt+Enter in the panel: remember the highlighted action as its plugin's default;
    /// clear it if it already is, or is the row's command; a plugin-less one is ignored.
    pub(super) fn toggle_default(&mut self) {
        let Some((plugin, action_id)) = self.app.selected_default() else {
            return;
        };
        let request = self.backend.set_default(plugin, action_id, Instant::now());
        self.app.default_sent(request);
        self.redraw();
    }

    pub(super) fn finish_default(&mut self, id: u64, saved: bool) {
        match self.app.finish_default(id, saved) {
            app::DefaultUpdate::Ignored => return,
            app::DefaultUpdate::Refresh => self.send_query(app::QueryChange::RefreshPanel),
            app::DefaultUpdate::Unconfirmed => {}
        }
        self.redraw();
    }

    /// Ctrl+C/X: hand the selected text to the core's `copy` command, which
    /// writes it with `wl-copy`. Whether there was a selection to copy.
    pub(super) fn copy_selection(&mut self) -> bool {
        let Some((start, end)) = self.app.selection() else {
            return false;
        };

        let text = self.app.query[start..end].to_string();
        self.backend.command(&Action::Copy { text }, Instant::now())
    }
}
