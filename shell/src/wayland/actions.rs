use std::time::{Duration, Instant};

use calloop::timer::{TimeoutAction, Timer};

use crate::app;
use crate::session::backend;
use wayrun_core::wire::{Action, ActionItem};

use super::Shell;

impl Shell {
    /// Every editing path — typing, paste, IME — funnels here into one search
    /// line, and cancels a panel resume before its reply re-opens the panel.
    pub(super) fn query_changed(&mut self) {
        self.app.cancel_panel_resume();
        self.resend_query();
    }

    /// Re-send the current query, leaving a pending panel resume in place.
    fn resend_query(&mut self) {
        let now = Instant::now();
        let search_id = backend::search(&self.app.query);
        if self.app.query.is_empty() {
            // No query is no result set: the list clears in place.
            self.app.cancel_held_submit();
            self.app.apply_results(Vec::new(), now);
            self.redraw();
        } else if self.app.search_sent(search_id, now) {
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

    /// Usage recording first, then exactly one command line to the core.
    pub(super) fn submit(&mut self, now: Instant) {
        if self.app.preedit_active {
            return;
        }

        // The rows on screen still answer the previous query; wait for the one
        // the field has already asked for instead of launching a stale row.
        if self.app.hold_submit() {
            return;
        }

        let Some(launch) = self.app.selected_row() else {
            return;
        };

        self.record_row_for(&launch.target, &launch.effective);

        // Enter runs the remembered default action when the row has one, but
        // usage above stays keyed to the row's own command.
        backend::command(&launch.effective);

        self.schedule_dismiss(now);
    }

    /// Record a row in the usage counts, unless the command about to run is a
    /// clipboard write: a copy is no re-launchable target.
    fn record_row_for(&self, target: &Action, runs: &Action) {
        if matches!(runs, Action::Copy { .. }) {
            return;
        }
        backend::record(target);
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
        if self.app.preedit_active {
            return;
        }
        self.app.cancel_held_submit();
        if self.app.open_actions() {
            self.retarget_panel(now);
        }
    }

    pub(super) fn close_panel(&mut self, now: Instant) {
        // The user closed it: a panel action's pending reply must not bring it back.
        self.app.cancel_panel_resume();
        if self.app.menu.take().is_some() {
            self.retarget_panel(now);
        }
    }

    /// Enter in the panel: run the highlighted command, or step into its group.
    pub(super) fn menu_enter(&mut self, now: Instant) {
        match self.app.menu_enter() {
            app::MenuEnter::Run(action) => self.execute_action(&action, now),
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
        backend::default(plugin, action_id);
        self.keep_panel(&action);
    }

    /// One action-panel command: record the row, run the action and dismiss.
    fn execute_action(&mut self, action: &ActionItem, now: Instant) {
        let Some(command) = &action.action else {
            return;
        };
        if let Some(launch) = self.app.selected_row() {
            self.record_row_for(&launch.target, command);
        }
        backend::command(command);
        self.schedule_dismiss(now);
    }

    /// Re-send the query with the panel held open on `action`, so the reply
    /// shows the change where the user made it.
    fn keep_panel(&mut self, action: &ActionItem) {
        self.app.keep_panel(action);
        self.resend_query();
    }

    /// Ctrl+C/X: hand the selected text to the core's `copy` command, which
    /// writes it with `wl-copy`. Whether there was a selection to copy.
    pub(super) fn copy_selection(&self) -> bool {
        let Some((start, end)) = self.app.selection() else {
            return false;
        };

        let text = self.app.query[start..end].to_string();
        backend::command(&Action::Copy { text });
        true
    }
}
