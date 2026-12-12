use std::collections::HashMap;
use std::mem;
use std::time::Instant;

use wayrun_core::wire::{Action, ResultItem, SearchResults};

use wayrun_ui::present::{ROW_RISE, RowMotion};

use super::State;

#[derive(Debug, PartialEq)]
pub enum ResultUpdate {
    Ignored,
    Applied,
    Submit(Launch),
}

/// A list or panel launch: what usage records and what actually runs.
#[derive(Debug, Clone, PartialEq)]
pub struct Launch {
    pub record: Option<Action>,
    pub effective: Action,
}

impl Launch {
    pub(super) fn new(row: &ResultItem, effective: &Action) -> Self {
        // Only the row's own command counts toward ranking. Copies never count.
        let record = match effective {
            Action::Copy { .. } => None,
            _ => row.on_click.clone(),
        };
        Self {
            record,
            effective: effective.clone(),
        }
    }
}

/// Shell-local matching across snapshots. Only motion may fall back to a title.
#[derive(Debug, PartialEq, Eq, Hash)]
pub(super) enum ResultId {
    Command(String),
    Title(String),
}

impl ResultId {
    pub(super) fn for_panel(row: &ResultItem) -> Option<Self> {
        row.on_click
            .as_ref()
            .map(|action| Self::Command(action.key()))
    }

    fn for_motion(row: &ResultItem) -> Self {
        Self::for_panel(row).unwrap_or_else(|| Self::Title(row.title.clone()))
    }

    /// A duplicate stays ambiguous even if only one occurrence is on screen.
    fn positions(rows: &[ResultItem]) -> HashMap<Self, Option<usize>> {
        let mut positions = HashMap::with_capacity(rows.len());
        for (index, row) in rows.iter().enumerate() {
            positions
                .entry(Self::for_motion(row))
                .and_modify(|slot| *slot = None)
                .or_insert(Some(index));
        }
        positions
    }

    pub(super) fn unique_panel_index(&self, rows: &[ResultItem]) -> Option<usize> {
        let mut matches = rows
            .iter()
            .enumerate()
            .filter(|(_, row)| Self::for_panel(row).as_ref() == Some(self));
        let (index, _) = matches.next()?;
        matches.next().is_none().then_some(index)
    }
}

/// A blank icon spec means "no icon", so a re-send compares equal.
fn normalize_icons(items: Vec<ResultItem>) -> Vec<ResultItem> {
    items
        .into_iter()
        .map(|mut item| {
            item.icon = item.icon.filter(|spec| !spec.is_empty());
            item
        })
        .collect()
}

impl State {
    /// Enter waits for the final result, unlike a click on a specific row.
    pub fn submit_row(&mut self) -> Option<Launch> {
        if self.preedit_active {
            return None;
        }
        if let Some(search) = &mut self.search {
            search.held_query = Some(self.query.clone());
            return None;
        }
        self.selected_row()
    }

    /// A click targets a visible row, never a future search result.
    pub fn click_row(&mut self, index: usize) -> Option<Launch> {
        if self.search.is_some() || self.preedit_active || index >= self.rows.len() {
            return None;
        }
        self.cursor.selected = index;
        self.contain();
        self.selected_row()
    }

    /// The selected row's launch fields.
    fn selected_row(&self) -> Option<Launch> {
        if self.saving_default() {
            return None;
        }
        let row = self.rows.get(self.cursor.selected)?;
        let target = row.on_click.as_ref()?;
        let effective = super::menu::default_entry(&row.actions)
            .and_then(|action| action.action.as_ref())
            .unwrap_or(target);
        Some(Launch::new(row, effective))
    }

    pub fn apply_results(&mut self, items: Vec<ResultItem>, now: Instant) {
        let refresh = self.search.take();
        let was_pending = refresh.is_some();
        if let Some(search) = refresh {
            self.rows = search.previous;
        }
        let rows_changed = self.replace_result_rows(normalize_icons(items), now);
        if let Some((row_key, key)) = self.panel_resume.take() {
            self.resume_panel(&row_key, &key);
        } else if !rows_changed && !was_pending {
            return;
        }
        self.contain();
        self.retarget_height(now);
    }

    /// A notification can already be queued when the next query is sent.
    pub fn receive_results(
        &mut self,
        payload: SearchResults<Vec<ResultItem>>,
        final_payload: bool,
        now: Instant,
    ) -> ResultUpdate {
        let Some(search) = self
            .search
            .as_ref()
            .filter(|search| search.id == payload.search_id)
        else {
            return ResultUpdate::Ignored;
        };
        if !final_payload {
            return ResultUpdate::Ignored;
        }
        let submit = search.held_query.as_ref() == Some(&self.query);
        self.apply_results(payload.items, now);
        if submit && let Some(launch) = self.submit_row() {
            ResultUpdate::Submit(launch)
        } else {
            ResultUpdate::Applied
        }
    }

    /// The panel takes the keyboard without cancelling the search.
    pub(super) fn cancel_held_submit(&mut self) {
        if let Some(search) = &mut self.search {
            search.held_query = None;
        }
    }

    fn replace_result_rows(&mut self, items: Vec<ResultItem>, now: Instant) -> bool {
        // An identical re-send is dropped so it cannot reset the selection.
        if self.rows == items && !self.rows.is_empty() {
            return false;
        }

        // A list appearing from nothing plays the entrance; a refresh swaps its
        // rows in place, since a fade per keystroke reads as a flicker.
        let entering = self.rows.is_empty();
        // The selection resets to row 0 below, so the new window starts at 0 and
        // `index` is its screen slot; the old offset is measured from the old one.
        let max_rows = self.layout().max_rows;
        let old_first = self.cursor.first as isize;
        let old_motion = mem::replace(&mut self.row_motion, vec![None; items.len()]);
        if entering && !self.presentation.reduce_motion {
            self.row_motion[..items.len().min(max_rows)].fill(Some(RowMotion {
                offset: ROW_RISE,
                alpha: 0.0,
                started: now,
            }));
        } else if !self.presentation.reduce_motion && !items.is_empty() {
            let old = ResultId::positions(&self.rows);
            for (id, index) in ResultId::positions(&items) {
                let Some(index) = index.filter(|&index| index < max_rows) else {
                    continue;
                };
                let Some(&Some(previous)) = old.get(&id) else {
                    continue;
                };
                let from_slot = previous as isize - old_first;
                // Only a row that was on screen slides; one from outside the
                // window would otherwise fly in from far below the card.
                if !(0..max_rows as isize).contains(&from_slot) {
                    continue;
                }
                // Start from where the row is drawn, so a payload landing
                // mid-slide continues the motion instead of snapping back.
                let (alpha, offset) = old_motion
                    .get(previous)
                    .copied()
                    .flatten()
                    .map_or((1.0, 0.0), |motion| motion.sample(now));
                let offset = offset + (from_slot as f32 - index as f32) * wayrun_ui::geom::ROW_H;
                self.row_motion[index] = (offset.abs() > 0.5 || alpha < 1.0).then_some(RowMotion {
                    offset,
                    alpha,
                    started: now,
                });
            }
        }
        self.rows = items;

        // A fresh payload starts at the top row, and any open panel is stale; a
        // local removal and an identical re-send keep the cursor.
        self.cursor.selected = 0;
        self.menu = None;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::test_support::{item, run, state};
    use crate::app::{Body, QueryChange, QueryUpdate};
    use std::time::Duration;
    use std::time::Instant;
    use wayrun_core::wire::ActionItem;

    #[test]
    fn a_title_equal_to_a_command_key_is_not_the_same_result() {
        let command = run("open");
        let info = item(&command.key(), None, None, None);
        let row = item("File", None, Some(command), None);
        assert_ne!(ResultId::for_motion(&info), ResultId::for_motion(&row));
        assert_eq!(ResultId::for_panel(&info), None);
    }

    fn reply(id: u64, items: Vec<ResultItem>) -> SearchResults<Vec<ResultItem>> {
        SearchResults {
            search_id: id,
            items,
        }
    }

    #[test]
    fn clicks_on_old_or_partial_rows_do_not_queue_a_launch() {
        let mut state = state();
        let now = Instant::now();
        let rows = |names: &[&str]| {
            names
                .iter()
                .map(|name| item(name, None, Some(run(name)), None))
                .collect()
        };
        state.apply_results(rows(&["a1", "a2", "a3"]), now);
        state.query = "b".into();
        state.search_sent(1, now);
        assert!(state.click_row(2).is_none());
        assert_eq!(state.cursor.selected, 0);

        assert_eq!(
            state.receive_results(reply(1, rows(&["b1", "b2"])), false, now),
            ResultUpdate::Ignored
        );
        assert!(state.rows.is_empty());
        assert!(state.click_row(1).is_none());
        assert_eq!(state.cursor.selected, 0);
        assert_eq!(
            state.receive_results(reply(1, rows(&["b3"])), true, now),
            ResultUpdate::Applied
        );
    }

    #[test]
    fn a_pending_click_preserves_a_held_enter() {
        let mut state = state();
        let now = Instant::now();
        state.query = "b".into();
        state.search_sent(1, now);
        let rows = vec![item("b", None, Some(run("b")), None)];
        state.receive_results(reply(1, rows.clone()), false, now);
        assert!(state.submit_row().is_none());
        assert!(state.click_row(0).is_none());
        assert_eq!(
            state.receive_results(reply(1, rows), true, now),
            ResultUpdate::Submit(Launch {
                record: Some(run("b")),
                effective: run("b")
            })
        );
    }

    #[test]
    fn only_valid_clicks_outside_preedit_select_and_launch_a_settled_row() {
        let mut state = state();
        state.apply_results(
            vec![
                item("one", None, Some(run("one")), None),
                item("two", None, Some(run("two")), None),
            ],
            Instant::now(),
        );
        assert!(state.click_row(2).is_none());
        assert_eq!(state.cursor.selected, 0);
        state.preedit_active = true;
        assert!(state.click_row(1).is_none());
        assert_eq!(state.cursor.selected, 0);
        state.preedit_active = false;
        assert_eq!(state.click_row(1).unwrap().effective, run("two"));
        assert_eq!(state.cursor.selected, 1);
    }

    #[test]
    fn enter_waits_for_the_payload_of_the_query_it_was_pressed_for() {
        let mut state = state();
        let now = Instant::now();
        state.query = "s rust".to_string();
        assert!(state.search_sent(1, now));

        assert!(state.submit_row().is_none());
        state.query.push_str(" async");
        let payload = reply(
            1,
            vec![item("Search: s rust", None, Some(run("old")), None)],
        );
        assert_eq!(
            state.receive_results(payload, true, now),
            ResultUpdate::Applied
        );
    }

    #[test]
    fn the_held_enter_runs_once_the_payload_lands() {
        let mut state = state();
        let now = Instant::now();
        state.query = "s rust".to_string();
        assert!(state.search_sent(1, now));
        assert!(state.submit_row().is_none());

        let payload = reply(
            1,
            vec![item("Search: s rust", None, Some(run("rust")), None)],
        );
        assert_eq!(
            state.receive_results(payload.clone(), true, now),
            ResultUpdate::Submit(Launch {
                record: Some(run("rust")),
                effective: run("rust")
            })
        );
        assert_eq!(
            state.receive_results(payload, true, now),
            ResultUpdate::Ignored
        );
    }

    #[test]
    fn a_resend_or_panel_cancels_enter_but_keeps_the_search() {
        let mut state = state();
        let now = Instant::now();
        state.query = "rust".into();
        state.search_sent(1, now);
        assert!(state.submit_row().is_none());
        state.search_sent(2, now);
        let rows = vec![item("rust", None, Some(run("rust")), None)];
        assert_eq!(
            state.receive_results(reply(2, rows.clone()), true, now),
            ResultUpdate::Applied
        );

        state.search_sent(3, now);
        assert!(state.submit_row().is_none());
        assert!(!state.open_actions(), "this row has no actions");
        assert_eq!(
            state.receive_results(reply(3, rows), true, now),
            ResultUpdate::Applied
        );
    }

    #[test]
    fn queued_results_for_the_same_text_do_not_complete_a_new_search() {
        let mut state = state();
        let now = Instant::now();
        state.query = "s rust".to_string();
        state.search_sent(1, now);
        assert!(state.submit_row().is_none());
        state.search_sent(2, now);
        assert!(state.submit_row().is_none());

        for final_payload in [false, true] {
            let payload = SearchResults {
                search_id: 1,
                items: vec![item("Old", None, Some(run("old")), None)],
            };
            assert_eq!(
                state.receive_results(payload, final_payload, now),
                ResultUpdate::Ignored
            );
            assert!(state.rows.is_empty());
            assert_eq!(state.search_started(), Some(now));
        }

        let payload = SearchResults {
            search_id: 2,
            items: vec![item("New", None, Some(run("new")), None)],
        };
        assert_eq!(
            state.receive_results(payload.clone(), false, now),
            ResultUpdate::Ignored
        );
        assert!(state.search_started().is_some());
        assert_eq!(
            state.receive_results(payload.clone(), true, now),
            ResultUpdate::Submit(Launch {
                record: Some(run("new")),
                effective: run("new")
            })
        );
        assert_eq!(state.selected_row().unwrap().effective, run("new"));
        assert_eq!(
            state.receive_results(payload, true, now),
            ResultUpdate::Ignored
        );
    }

    #[test]
    fn only_the_latest_edit_times_out_and_a_late_final_cannot_launch() {
        use wayrun_ui::view::BackendIssue;

        let mut state = state();
        let now = Instant::now();
        let timeout = Duration::from_secs(6);
        state.query = "a".into();
        state.query_sent(QueryChange::Edit, 1, now);
        state.query.push('b');
        let edit = now + Duration::from_secs(1);
        state.query_sent(QueryChange::Edit, 2, edit);
        assert_eq!(
            state.poll_search(now + timeout, timeout),
            Some(Duration::from_secs(1))
        );
        let payload = SearchResults {
            search_id: 2,
            items: vec![item("partial", None, Some(run("example")), None)],
        };
        state.receive_results(payload.clone(), false, edit);
        assert!(state.submit_row().is_none());
        let deadline = edit + timeout;
        assert_eq!(state.poll_search(deadline, timeout), Some(Duration::ZERO));
        assert!(state.rows.is_empty());
        assert_eq!(
            state.frame(deadline).footer.backend_issue,
            Some(BackendIssue::SearchTimeout)
        );
        assert_eq!(state.poll_search(deadline, timeout), None);
        for final_payload in [false, true] {
            assert_eq!(
                state.receive_results(payload.clone(), final_payload, deadline),
                ResultUpdate::Ignored
            );
        }
        state.query_sent(QueryChange::Edit, 3, deadline);
        assert_eq!(state.frame(deadline).footer.backend_issue, None);
        assert_eq!(
            state.receive_results(
                SearchResults {
                    search_id: 3,
                    ..payload
                },
                true,
                deadline
            ),
            ResultUpdate::Applied
        );
    }

    #[test]
    fn an_unsent_query_discards_partial_rows_and_held_enter() {
        let mut state = state();
        let now = Instant::now();
        state.query = "old".into();
        state.search_sent(1, now);
        let rows = vec![item("old", None, Some(run("old")), None)];
        state.receive_results(reply(1, rows.clone()), false, now);
        assert!(state.submit_row().is_none());

        state.query = "new".into();
        state.clear_search(now);
        assert_eq!(state.query, "new");
        assert_eq!(state.search_started(), None);
        assert!(state.rows.is_empty());
        assert_eq!(
            state.receive_results(reply(1, rows), true, now),
            ResultUpdate::Ignored
        );
        assert!(state.submit_row().is_none());
    }

    #[test]
    fn clearing_and_reopening_invalidate_the_pending_search() {
        let mut state = state();
        let now = Instant::now();
        state.query = "query".to_string();
        state.search_sent(1, now);
        state.receive_results(
            reply(1, vec![item("Old", None, Some(run("old")), None)]),
            false,
            now,
        );
        assert!(state.submit_row().is_none());
        state.query.clear();
        assert_eq!(
            state.query_sent(QueryChange::Edit, 2, now),
            QueryUpdate::Cleared
        );
        assert!(state.rows.is_empty());
        assert!(state.search_started().is_none());
        let old = SearchResults {
            search_id: 1,
            items: vec![item("Old", None, None, None)],
        };
        assert_eq!(state.receive_results(old, true, now), ResultUpdate::Ignored);

        state.query = "query".to_string();
        state.search_sent(2, now);
        state.hidden();
        state.shown(now);
        state.query = "query".to_string();
        state.search_sent(3, now);
        let old = SearchResults {
            search_id: 2,
            items: vec![item("Old", None, None, None)],
        };
        assert_eq!(state.receive_results(old, true, now), ResultUpdate::Ignored);
        assert!(state.rows.is_empty());
        assert!(state.search_started().is_some());
    }

    #[test]
    fn enter_without_a_selected_row_does_nothing() {
        let mut state = state();
        assert!(state.submit_row().is_none());
    }

    #[test]
    fn preedit_blocks_both_holding_and_releasing_enter() {
        let mut state = state();
        let now = Instant::now();
        state.query = "rust".into();
        let rows = vec![item("rust", None, Some(run("rust")), None)];
        state.apply_results(rows.clone(), now);
        state.preedit_active = true;
        assert!(state.submit_row().is_none());

        state.search_sent(1, now);
        assert!(state.submit_row().is_none());
        state.preedit_active = false;
        assert_eq!(
            state.receive_results(reply(1, rows.clone()), true, now),
            ResultUpdate::Applied
        );

        state.search_sent(2, now);
        assert!(state.submit_row().is_none());
        state.preedit_active = true;
        assert_eq!(
            state.receive_results(reply(2, rows), true, now),
            ResultUpdate::Applied
        );
    }

    #[test]
    fn a_pending_search_shows_loading_after_the_delay() {
        let mut state = state();
        state.query = "query".to_string();
        let now = Instant::now();
        state.search_sent(1, now);

        assert!(matches!(
            state.frame(now + Duration::from_millis(100)).body,
            Body::Loading { elapsed: None }
        ));
        assert!(matches!(
            state.frame(now + Duration::from_millis(200)).body,
            Body::Loading { elapsed: Some(_) }
        ));

        state.apply_results(Vec::new(), now + Duration::from_millis(200));
        assert!(matches!(
            state.frame(now + Duration::from_millis(300)).body,
            Body::List(_)
        ));
    }

    #[test]
    fn a_fast_identical_refresh_hides_rows_and_restores_the_scroll_window() {
        let mut state = state();
        let now = Instant::now();
        state.query = "file".into();
        let rows: Vec<_> = (0..10)
            .map(|i| item(&i.to_string(), None, Some(run(&i.to_string())), None))
            .collect();
        state.apply_results(rows.clone(), now);
        state.presentation.snap_to(state.content_height(), now);
        state.cursor.selected = 6;
        state.cursor.first = 4;
        let height = state.card_height();
        state.query_sent(QueryChange::Edit, 2, now);
        assert!(state.rows.is_empty());
        assert_eq!(state.content_height(), height);
        let reply_at = now + Duration::from_millis(10);
        assert!(state.defer_search_frame(reply_at));
        state.receive_results(reply(2, rows), true, reply_at);
        assert!(!state.defer_search_frame(reply_at));
        assert_eq!(state.cursor.selected, 6);
        assert_eq!(state.cursor.first, 4);
    }

    #[test]
    fn repeated_deletions_share_one_frame_deadline_and_clearing_bypasses_it() {
        let mut state = state();
        let now = Instant::now();
        state.query = "abc".into();
        state.apply_results(vec![item("old", None, Some(run("old")), None)], now);
        state.query.pop();
        state.query_sent(QueryChange::Edit, 1, now);
        assert!(state.defer_search_frame(now));
        assert!(state.click_row(0).is_none());
        state.query.pop();
        state.query_sent(QueryChange::Edit, 2, now + Duration::from_millis(12));
        assert!(state.defer_search_frame(now + Duration::from_millis(15)));
        assert!(!state.defer_search_frame(now + Duration::from_millis(16)));
        assert!(matches!(
            state.frame(now + Duration::from_millis(16)).body,
            Body::Loading { elapsed: None }
        ));

        let later = now + Duration::from_millis(20);
        state.apply_results(vec![item("a", None, Some(run("a")), None)], later);
        state.query.push('b');
        state.query_sent(QueryChange::Edit, 3, later);
        assert!(state.defer_search_frame(later));
        state.query.clear();
        state.query_sent(QueryChange::Edit, 4, later);
        assert!(!state.defer_search_frame(later));
        assert!(state.rows.is_empty());
    }

    #[test]
    fn slow_search_expands_once_and_reduced_motion_stays_static() {
        let now = Instant::now();
        let mut state = state();
        state.presentation.reduce_motion = true;
        state.query = "a".into();
        let initial = state.card_height();
        state.query_sent(QueryChange::Edit, 1, now);
        assert!(!state.defer_search_frame(now));
        assert_eq!(state.content_height(), initial);
        let later = now + Duration::from_millis(160);
        assert!(state.show_loading(now, later));
        assert!(state.card_height() > initial);
        assert!(!state.animating(later));
        assert!(matches!(
            state.frame(later).body,
            Body::Loading {
                elapsed: Some(Duration::ZERO)
            }
        ));
        state.query.push('b');
        state.query_sent(QueryChange::Edit, 2, later);
        assert_eq!(state.search_started(), Some(now));
        state.apply_results(Vec::new(), later);
        assert!(!state.show_loading(now, later));
        assert_eq!(state.card_height(), state.layout().content_h(0));
    }

    #[test]
    fn a_second_keystroke_keeps_the_loading_clock() {
        let mut state = state();
        let now = Instant::now();
        state.query = "a".into();
        assert_eq!(
            state.query_sent(QueryChange::Edit, 1, now),
            QueryUpdate::Started
        );
        state.query.push('b');
        assert_eq!(
            state.query_sent(QueryChange::Edit, 2, now + Duration::from_millis(100)),
            QueryUpdate::Continued
        );
        assert_eq!(state.search_started(), Some(now));

        state.apply_results(Vec::new(), now + Duration::from_millis(200));
        assert_eq!(
            state.query_sent(QueryChange::Edit, 3, now + Duration::from_millis(300)),
            QueryUpdate::Started
        );
    }

    #[test]
    fn a_partial_payload_keeps_the_loading_state() {
        let mut state = state();
        state.query = "query".to_string();
        let now = Instant::now();
        state.search_sent(1, now);

        state.receive_results(reply(1, vec![item("Files", None, None, None)]), false, now);
        assert!(state.rows.is_empty());
        assert!(matches!(
            state.frame(now + Duration::from_millis(200)).body,
            Body::Loading { elapsed: Some(_) }
        ));

        state.apply_results(Vec::new(), now + Duration::from_millis(300));
        assert!(matches!(
            state.frame(now + Duration::from_millis(400)).body,
            Body::List(_)
        ));
    }

    #[test]
    fn a_final_payload_identical_to_the_partial_still_completes() {
        let mut state = state();
        state.query = "query".to_string();
        let now = Instant::now();
        state.search_sent(1, now);
        let rows = vec![item("Files", None, None, None)];

        state.receive_results(reply(1, rows.clone()), false, now);
        state.apply_results(rows, now + Duration::from_millis(10));

        assert_eq!(state.rows[0].title, "Files");
    }

    #[test]
    fn the_result_dedupe_matches_the_payload_it_was_built_from() {
        let mut state = state();
        let items = vec![
            item("Files", None, None, None),
            item(
                "Firefox",
                Some("Browser"),
                Some(Action::Launch {
                    desktop_id: "firefox.desktop".to_string(),
                }),
                Some("/i.svg"),
            ),
        ];
        let now = Instant::now();
        state.apply_results(items.clone(), now);

        state.cursor.selected = 1;
        // an identical re-send must not reset the selection
        state.apply_results(items.clone(), now);
        assert_eq!(state.cursor.selected, 1);

        let changed = vec![
            item("Files", None, None, None),
            item(
                "Firefox",
                Some("Browser"),
                Some(run("firefox")),
                Some("/i.svg"),
            ),
        ];
        state.apply_results(changed, now);
        // a genuinely new payload starts from the top row: what the cursor
        // pointed at has changed
        assert_eq!(state.cursor.selected, 0);
        assert_eq!(state.rows[1].on_click.as_ref(), Some(&run("firefox")));
    }

    #[test]
    fn the_card_height_springs_towards_a_new_payload() {
        let mut state = state();
        state.query = "query".to_string();
        state.presentation.entrance_started = true;
        let now = Instant::now();
        let rows = |count: usize| {
            (0..count)
                .map(|index| item(&format!("row{index}"), None, None, None))
                .collect::<Vec<_>>()
        };
        let start = state.card_height();
        assert_eq!(start, state.layout().empty_h());

        state.apply_results(rows(4), now);
        let target = state.layout().content_h(4);
        assert_eq!(state.presentation.card_target, target);
        assert_eq!(state.card_height(), start, "the event itself does not jump");

        state.advance(now + Duration::from_millis(40));
        let mid = state.card_height();
        assert!(
            mid > start && mid < target,
            "{mid} between {start} and {target}"
        );

        state.apply_results(rows(1), now + Duration::from_millis(60));
        let lower = state.layout().content_h(1);
        assert_eq!(state.presentation.card_target, lower);
        state.advance(now + Duration::from_secs(2));
        assert_eq!(state.card_height(), lower);
    }

    #[test]
    fn reduced_motion_settles_new_rows_at_once() {
        let mut state = state();
        state.query = "query".to_string();
        state.presentation.reduce_motion = true;
        state.apply_results(vec![item("A", None, Some(run("a")), None)], Instant::now());
        assert!(state.row_motion.iter().all(Option::is_none));
    }

    #[test]
    fn ambiguous_rows_do_not_inherit_motion_from_another_slot() {
        let now = Instant::now();
        for command in [None, Some(run("shared"))] {
            let a = item("same", Some("first"), command.clone(), None);
            let b = item("same", Some("second"), command, None);
            let other = item("same", None, Some(run("other")), None);
            let single = vec![a.clone(), other.clone()];
            let repeated = vec![other.clone(), a, b];
            for (old, new) in [(&single, &repeated), (&repeated, &single)] {
                let mut state = state();
                state.apply_results(old.clone(), now);
                state.apply_results(new.clone(), now + Duration::from_millis(300));
                for (row, motion) in state.rows.iter().zip(&state.row_motion) {
                    assert_eq!(motion.is_some(), row == &other, "{row:?}");
                }
            }
        }
    }

    #[test]
    fn an_offscreen_duplicate_also_prevents_a_slide() {
        let mut state = state();
        let now = Instant::now();
        let row = item("A", None, Some(run("shared")), None);
        state.apply_results(vec![item("B", None, None, None), row.clone()], now);
        let mut next = vec![row];
        next.resize_with(state.layout().max_rows, || item("filler", None, None, None));
        next.push(item("C", None, Some(run("shared")), None));
        state.apply_results(next, now + Duration::from_millis(300));
        assert!(state.row_motion[0].is_none());
    }

    #[test]
    fn a_row_from_outside_the_window_appears_in_place() {
        let mut state = state();
        state.query = "query".to_string();
        let now = Instant::now();
        let rows: Vec<_> = (0..8)
            .map(|index| {
                item(
                    &format!("r{index}"),
                    None,
                    Some(run(&format!("r{index}"))),
                    None,
                )
            })
            .collect();
        state.apply_results(rows.clone(), now);

        let mut next = rows;
        next.swap(0, 6);
        state.apply_results(next, now + Duration::from_millis(10));
        assert!(
            state.row_motion[0].is_none(),
            "r6 was off screen, no fly-in"
        );
        assert!(state.row_motion[6].is_none(), "r0 left the window");
    }

    #[test]
    fn only_a_list_appearing_from_nothing_plays_the_enter_fade() {
        let mut state = state();
        state.query = "query".to_string();
        let now = Instant::now();
        let a = item("A", None, Some(run("a")), None);
        let b = item("B", None, Some(run("b")), None);
        state.apply_results(vec![a.clone(), b], now);
        assert!(
            state
                .row_motion
                .iter()
                .flatten()
                .all(|motion| motion.alpha == 0.0)
        );

        let c = item("C", None, Some(run("c")), None);
        state.apply_results(vec![a.clone(), c.clone()], now + Duration::from_millis(300));
        assert!(
            state.row_motion.iter().all(Option::is_none),
            "a refresh swaps rows in place"
        );

        // Swapping two rows slides both instead of fading.
        state.apply_results(vec![c, a], now + Duration::from_millis(310));
        assert!(
            state
                .row_motion
                .iter()
                .flatten()
                .all(|motion| motion.alpha == 1.0)
        );
        assert_eq!(state.row_motion[0].unwrap().offset, wayrun_ui::geom::ROW_H);
    }

    #[test]
    fn a_slide_continues_from_where_the_row_is_drawn() {
        let mut state = state();
        state.query = "query".to_string();
        let now = Instant::now();
        let a = item("A", None, Some(run("a")), None);
        let b = item("B", None, Some(run("b")), None);
        state.apply_results(vec![a.clone(), b.clone()], now);
        state.apply_results(vec![b.clone(), a.clone()], now + Duration::from_millis(300));
        assert_eq!(state.row_motion[0].unwrap().offset, wayrun_ui::geom::ROW_H);

        // Halfway through that slide B is already most of the way up, so the
        // payload that sends it back down starts from there, not from slot 0.
        let halfway = now + Duration::from_millis(400);
        state.apply_results(vec![a, b], halfway);
        let offset = state.row_motion[1].unwrap().offset;
        assert!(
            offset > -wayrun_ui::geom::ROW_H && offset < -59.0,
            "carried {offset}"
        );
    }

    #[test]
    fn nothing_is_launched_without_a_target() {
        let mut state = state();
        let items = vec![item("Files", None, None, None)];
        state.apply_results(items, Instant::now());
        assert_eq!(state.selected_row(), None);
    }

    #[test]
    fn enter_uses_the_default_action_but_records_the_row_command() {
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
        row.actions = vec![ActionItem {
            title: "Open in terminal".to_string(),
            action: Some(Action::Terminal {
                uri: uri.to_string(),
            }),
            children: Vec::new(),
            icon: None,
            id: Some("terminal".to_string()),
            plugin: Some("file-search".to_string()),
            default: true,
        }];
        state.apply_results(vec![row], Instant::now());

        let launch = state.submit_row().unwrap();
        // what Enter runs
        assert_eq!(
            launch.effective,
            Action::Terminal {
                uri: uri.to_string()
            }
        );
        // what usage records, so the counts stay keyed to the row
        assert_eq!(
            launch.record,
            Some(Action::Open {
                uri: uri.to_string()
            })
        );
    }
}
