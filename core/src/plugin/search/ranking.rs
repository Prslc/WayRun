use std::cmp::Reverse;
use std::collections::HashMap;

use super::RankedRow;
use crate::plugin::Produced;
use crate::provider::SHOW_CAP;
use crate::system::db::usage::UsageKey;

/// Each row's usage key, aligned with `rows`, so the counts query and the merge
/// share one pass; a row with no command has no usage key.
pub(super) fn usage_keys(rows: &[RankedRow]) -> Vec<Option<UsageKey>> {
    rows.iter()
        .map(|(_, _, row)| row.item.on_click.as_ref().and_then(UsageKey::for_action))
        .collect()
}

/// Order the default providers' rows: the strongest kind first, then the most
/// picked of that kind, then the registry order that otherwise ties them.
pub(super) fn merge_ranked(
    rows: Vec<RankedRow>,
    keys: &[Option<UsageKey>],
    counts: &HashMap<UsageKey, u32>,
) -> Vec<Produced> {
    debug_assert_eq!(rows.len(), keys.len());
    // Materialize the sort keys first: a `sort_by_key` closure runs on every
    // comparison, and the usage lookup is a hash per call.
    let mut keyed: Vec<((u8, u32), u32, u32, Produced)> = rows
        .into_iter()
        .zip(keys)
        .map(|((rank, provider, row), key)| {
            let used = key
                .as_ref()
                .and_then(|key| counts.get(key))
                .copied()
                .unwrap_or(0);
            (rank.key(), used, provider, row)
        })
        .collect();
    keyed.sort_by_key(|(rank, used, provider, _)| (Reverse(*rank), Reverse(*used), *provider));
    keyed
        .into_iter()
        .map(|(_, _, _, row)| row)
        .take(SHOW_CAP)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugin::{Match, Rank};
    use crate::wire::{Action, ResultItem};

    fn row(title: &str, command: &str) -> ResultItem {
        ResultItem {
            title: title.to_string(),
            summary: None,
            on_click: Some(Action::Run {
                cmd: command.to_string(),
            }),
            icon: None,
            icon_shape: None,
            preview: None,
            actions: Vec::new(),
        }
    }

    fn ranked(kind: Match, provider: u32, title: &str) -> (Rank, u32, Produced) {
        let item = row(title, &format!("cmd {title}"));
        (
            Rank::title(kind),
            provider,
            Produced {
                plugin: format!("p{provider}"),
                item,
            },
        )
    }

    fn produced_row(title: &str, command: &str, plugin: &str) -> Produced {
        Produced {
            plugin: plugin.to_string(),
            item: row(title, command),
        }
    }

    /// `merge_ranked` with the keys the caller derives for these rows.
    fn merge(rows: Vec<RankedRow>, counts: &HashMap<UsageKey, u32>) -> Vec<Produced> {
        let keys = usage_keys(&rows);
        merge_ranked(rows, &keys, counts)
    }

    /// A prefix command never hides an exact app, whatever the registry order says.
    #[test]
    fn an_exact_row_leads_a_prefix_one_from_an_earlier_provider() {
        let rows = vec![
            ranked(Match::Prefix, 1, "command"),
            ranked(Match::Exact, 2, "the app"),
        ];
        let merged = merge(rows, &HashMap::default());
        assert_eq!(merged[0].item.title, "the app");
        assert_eq!(merged[0].plugin, "p2");
    }

    /// Within one kind the row picked more often leads, and otherwise the
    /// registry order stands.
    #[test]
    fn a_used_row_leads_its_own_kind() {
        let rows = vec![
            ranked(Match::Exact, 1, "first"),
            ranked(Match::Exact, 2, "second"),
        ];
        // the usage table is keyed by the canonical action, not the command
        let key = UsageKey::for_action(rows[1].2.item.on_click.as_ref().unwrap()).unwrap();
        let counts = HashMap::from([(key, 3)]);
        assert_eq!(merge(rows, &counts)[0].item.title, "second");

        let rows = vec![
            ranked(Match::Exact, 1, "first"),
            ranked(Match::Exact, 2, "second"),
        ];
        assert_eq!(merge(rows, &HashMap::default())[0].item.title, "first");
    }

    #[test]
    fn a_missing_command_keeps_usage_aligned_with_the_following_row() {
        let mut info = ranked(Match::Exact, 1, "info");
        info.2.item.on_click = None;
        let used = ranked(Match::Exact, 2, "used");
        let key = UsageKey::for_action(used.2.item.on_click.as_ref().unwrap()).unwrap();
        let merged = merge(vec![info, used], &HashMap::from([(key, 1)]));
        assert_eq!(merged[0].item.title, "used");
        assert_eq!(merged[1].item.title, "info");
    }

    /// A provider that only lists sits below every scored row and keeps its own order.
    #[test]
    fn a_listed_row_sits_below_a_scored_one() {
        let rows = vec![
            (Rank::Listed(0), 0, produced_row("first", "a", "p0")),
            (
                Rank::title(Match::Loose),
                1,
                produced_row("scored", "b", "p1"),
            ),
            (Rank::Listed(1), 0, produced_row("second", "c", "p0")),
        ];
        let merged = merge(rows, &HashMap::default());
        let titles: Vec<&str> = merged.iter().map(|row| row.item.title.as_str()).collect();
        assert_eq!(titles, ["scored", "first", "second"]);
    }

    /// Usage reorders rows within a tier, never across the listed/scored line.
    #[test]
    fn usage_cannot_lift_a_listed_row_above_a_scored_one() {
        let rows = vec![
            (Rank::Listed(0), 0, produced_row("plugin", "a", "p0")),
            (
                Rank::title(Match::Loose),
                1,
                produced_row("builtin", "b", "p1"),
            ),
        ];
        let key = UsageKey::for_action(rows[0].2.item.on_click.as_ref().unwrap()).unwrap();
        let counts = HashMap::from([(key, 100)]);
        assert_eq!(merge(rows, &counts)[0].item.title, "builtin");
    }

    /// The merge orders by the weight a provider computed, not by the kind band:
    /// a title word beats a description's prefix but not its exact match.
    #[test]
    fn a_scaled_weight_orders_across_kinds() {
        let rows = vec![
            (
                Rank::Scored(500),
                0,
                produced_row("title substring", "a", "p0"),
            ),
            (
                Rank::Scored(2500),
                0,
                produced_row("summary prefix", "b", "p0"),
            ),
            (
                Rank::title(Match::Word),
                0,
                produced_row("title word", "c", "p0"),
            ),
            (
                Rank::Scored(5000),
                0,
                produced_row("summary exact", "d", "p0"),
            ),
        ];
        let merged = merge(rows, &HashMap::default());
        let titles: Vec<&str> = merged.iter().map(|row| row.item.title.as_str()).collect();
        assert_eq!(
            titles,
            [
                "summary exact",
                "title word",
                "summary prefix",
                "title substring"
            ]
        );
    }

    #[test]
    fn relevance_beats_usage_before_the_stable_cutoff() {
        let mut rows: Vec<_> = (0..SHOW_CAP)
            .map(|at| ranked(Match::Prefix, 0, &format!("row {at}")))
            .collect();
        let frequent =
            UsageKey::for_action(rows[SHOW_CAP - 1].2.item.on_click.as_ref().unwrap()).unwrap();
        rows.push(ranked(Match::Exact, 1, "exact"));

        let merged = merge(rows, &HashMap::from([(frequent, u32::MAX)]));
        assert_eq!(merged.len(), SHOW_CAP);
        assert_eq!(merged[0].item.title, "exact");
        assert_eq!(merged[1].item.title, format!("row {}", SHOW_CAP - 1));
        for (at, row) in merged[2..].iter().enumerate() {
            assert_eq!(row.item.title, format!("row {at}"));
        }
    }

    #[test]
    fn the_payload_is_capped() {
        let rows: Vec<_> = (0..SHOW_CAP as u32 + 10)
            .map(|at| ranked(Match::Exact, 0, &format!("row {at}")))
            .collect();
        assert_eq!(merge(rows, &HashMap::default()).len(), SHOW_CAP);
    }
}
