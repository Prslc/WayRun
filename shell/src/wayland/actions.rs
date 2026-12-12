use std::time::Instant;

use calloop::timer::{TimeoutAction, Timer};

use crate::app::{self, Effect, Input};
use crate::session::clipboard;
use wayrun_core::wire::Action;

use super::Shell;

impl Shell {
    pub(super) fn handle_input(&mut self, input: Input<'_>, now: Instant) {
        let update = self.app.update(input, now);
        self.needs_full |= update.panel_changed;
        match update.effect {
            Effect::None if !update.panel_changed => return,
            Effect::None | Effect::Redraw => {}
            Effect::FieldChanged { edited, from_ime } => {
                self.ime_field_edited(from_ime);
                if edited {
                    self.send_query(app::QueryChange::Edit, now);
                }
            }
            Effect::ReadClipboard => {
                clipboard::read(&self.paste_jobs, self.paste_generation);
                return;
            }
            Effect::Copy { text, cut } => {
                let accepted = self.backend.command(&Action::Copy { text }, None, now);
                self.app.queue_busy(!accepted);
                if accepted && cut {
                    self.handle_input(Input::CutAccepted, now);
                    return;
                }
            }
            Effect::Launch(launch) => {
                if self
                    .backend
                    .command(&launch.effective, launch.record.as_ref(), now)
                {
                    self.dismiss(now);
                    return;
                }
                self.app.queue_busy(true);
            }
            Effect::Dismiss => {
                self.dismiss(now);
                return;
            }
            Effect::SaveDefault { scope, action_id } => {
                let request = self.backend.set_default(&scope, action_id.as_deref(), now);
                self.app.queue_busy(false);
                self.app.default_sent(request);
            }
            Effect::ResultsApplied => self.warm_results(),
        }
        self.redraw();
    }

    fn send_query(&mut self, change: app::QueryChange, now: Instant) {
        self.icons.discard_queued();
        let Some(search_id) = self.backend.search(&self.app.query, now) else {
            self.app.clear_search(now);
            self.app.queue_busy(true);
            self.backend.search("", now);
            self.needs_full = true;
            self.redraw();
            return;
        };
        match self.app.query_sent(change, search_id, now) {
            app::QueryUpdate::Cleared => self.redraw(),
            app::QueryUpdate::Continued => {}
            app::QueryUpdate::Started => {
                let loading_at = now + app::SEARCH_LOADING_DELAY;
                let first = self.app.search_frame_deadline().unwrap_or(loading_at);
                let _ = self.loop_handle.insert_source(
                    Timer::from_deadline(first),
                    move |_, _, state: &mut Shell| {
                        if state.app.search_started() != Some(now) {
                            return TimeoutAction::Drop;
                        }
                        let tick = Instant::now();
                        if tick < loading_at {
                            state.redraw();
                            return TimeoutAction::ToInstant(loading_at);
                        }
                        if state.app.show_loading(now, tick) {
                            state.redraw();
                        }
                        TimeoutAction::Drop
                    },
                );
            }
        }
    }

    pub(super) fn finish_default(&mut self, id: u64, saved: bool) {
        match self.app.finish_default(id, saved) {
            app::DefaultUpdate::Ignored => return,
            app::DefaultUpdate::Refresh => {
                self.send_query(app::QueryChange::RefreshPanel, Instant::now())
            }
            app::DefaultUpdate::Unconfirmed => {}
        }
        self.redraw();
    }
}
