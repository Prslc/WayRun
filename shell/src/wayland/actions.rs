use std::time::{Duration, Instant};

use calloop::timer::{TimeoutAction, Timer};

use crate::app;
use wayrun_core::wire::Action;

use super::Shell;

impl Shell {
    /// All editing paths (typing, paste, IME) start a new search.
    pub(super) fn query_changed(&mut self) {
        self.send_query(app::QueryChange::Edit);
    }

    fn send_query(&mut self, change: app::QueryChange<'_>) {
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
        self.backend.command(&launch.effective);
        self.schedule_dismiss(now);
    }

    /// The surface outlives a launch by `EXIT_DELAY_MS`. Without it a non-resident
    /// run can exit before the queued verb reaches the writer thread.
    fn schedule_dismiss(&mut self, now: Instant) {
        let at = now + Duration::from_millis(app::EXIT_DELAY_MS);
        self.app.dismiss_at = Some(at);
        let _ = self.loop_handle.insert_source(
            Timer::from_duration(Duration::from_millis(app::EXIT_DELAY_MS)),
            |deadline, _, state: &mut Shell| {
                if state.app.dismiss_at.is_some_and(|at| deadline >= at) {
                    state.dismiss(deadline);
                }
                TimeoutAction::Drop
            },
        );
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
        let Some(action) = self.app.selected_action() else {
            return;
        };
        let Some((plugin, action_id)) = self.app.selected_default() else {
            return;
        };
        self.backend.set_default(plugin, action_id);
        self.send_query(app::QueryChange::RefreshPanel(&action));
    }

    /// Ctrl+C/X: hand the selected text to the core's `copy` command, which
    /// writes it with `wl-copy`. Whether there was a selection to copy.
    pub(super) fn copy_selection(&mut self) -> bool {
        let Some((start, end)) = self.app.selection() else {
            return false;
        };

        let text = self.app.query[start..end].to_string();
        self.backend.command(&Action::Copy { text });
        true
    }
}
