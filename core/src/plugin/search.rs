mod ranking;
mod scheduler;

use std::collections::HashMap;

use rust_i18n::t;

use super::actions::decorate;
use super::rank::{Rank, Ranked};
use super::registry::{Entry, ensure_loaded, resolve_pending, snapshot};
use super::{Meta, Produced};
use crate::provider::path::PLUGIN_ID;
use crate::system::icon::find_icon_spec;
use crate::wire::ResultItem;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Route<'a> {
    Help,
    Keyword {
        keyword: &'a str,
        query: &'a str,
        input: &'a str,
    },
    Default(&'a str),
}

impl<'a> Route<'a> {
    /// A literal space distinguishes opening a plugin ("k ") from searching for "k".
    fn parse(input: &'a str) -> Self {
        if input.trim() == "?" {
            return Self::Help;
        }
        if let Some((keyword, query)) = input.split_once(' ')
            && !keyword.trim().is_empty()
        {
            return Self::Keyword {
                keyword: keyword.trim(),
                query: query.trim(),
                input,
            };
        }
        Self::Default(input)
    }

    /// Only a registered keyword consumes the first word.
    fn resolve(self, entries: &[Entry]) -> Self {
        match self {
            Self::Keyword { keyword, input, .. }
                if !entries.iter().any(|entry| entry.keyword == keyword) =>
            {
                Self::Default(input)
            }
            _ => self,
        }
    }
}

/// Run a search and surface its action panel: every row is decorated with its
/// secondary commands.
pub async fn dispatch(input: &str, emit: Option<super::Emit>) -> Vec<ResultItem> {
    crate::system::icon::remote_supersede();
    ensure_loaded().await;
    // A search that names a keyword only wakes that plugin's host; `?` lists
    // every name, so it resolves them all. A plain query wakes none.
    let route = Route::parse(input);
    match route {
        Route::Help => resolve_pending(None).await,
        Route::Keyword { keyword, .. } => resolve_pending(Some(keyword)).await,
        Route::Default(_) => {}
    }
    let entries = snapshot().await;
    dispatch_snapshot(&entries, route, emit, load_defaults()).await
}

/// A reload may replace even a provider with the same id during the search.
/// Keep the providers fixed and read defaults once, when the route needs them.
async fn dispatch_snapshot(
    entries: &[Entry],
    route: Route<'_>,
    emit: Option<super::Emit>,
    defaults: impl Future<Output = HashMap<String, String>>,
) -> Vec<ResultItem> {
    let items = match route.resolve(entries) {
        // Help cards have no commands, so they need no action panel.
        Route::Help => return help_rows(entries, &defaults.await),
        Route::Keyword {
            keyword,
            query,
            input,
        } => search_keyword(entries, keyword, query, input, emit).await,
        Route::Default(input) => search_default(entries, input).await,
    };
    decorate(entries, items, &defaults.await)
}

async fn load_defaults() -> HashMap<String, String> {
    tokio::task::spawn_blocking(crate::system::db::defaults::all)
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_default()
}

fn help_rows(reg: &[Entry], defaults: &HashMap<String, String>) -> Vec<ResultItem> {
    reg.iter()
        .map(|entry| {
            let meta = entry.plugin.meta();
            let usage = if entry.keyword.is_empty() {
                t!("help.usage_default")
            } else {
                t!("help.usage_keyword", keyword = entry.keyword)
            };
            let default = defaults.get(&*meta.id).map(String::as_str);
            identity_card(meta, help_summary(&usage, &meta.ready, default))
        })
        .collect()
}

async fn search_keyword(
    reg: &[Entry],
    keyword: &str,
    query: &str,
    input: &str,
    emit: Option<super::Emit>,
) -> Vec<Produced> {
    if query.is_empty()
        && let Some(entry) = reg.iter().find(|entry| entry.keyword == keyword)
    {
        let meta = entry.plugin.meta();
        // Keyword-only input opens the plugin: a host may serve a default
        // view (`top`), else the identity card.
        if let Ok(Some(items)) = entry.plugin.default_view().await
            && !items.is_empty()
        {
            return produced(&meta.id, fill_icons(&meta.icon, items));
        }
        return vec![Produced {
            plugin: meta.id.to_string(),
            item: identity_card(meta, meta.ready.clone()),
        }];
    }

    for entry in reg.iter().filter(|e| e.keyword == keyword) {
        if let Ok(results) = entry
            .plugin
            .search_streaming(query, input, emit.clone())
            .await
            && !results.is_empty()
        {
            let meta = entry.plugin.meta();
            return produced(&meta.id, fill_icons(&meta.icon, results));
        }
    }

    // A miss in a keyword's namespace never falls through to the default chain.
    Vec::new()
}

async fn search_default(reg: &[Entry], input: &str) -> Vec<Produced> {
    let rows = scheduler::collect(reg, input).await;
    // The query touches the shared connection, so it runs off the runtime's
    // workers; the keys go with it and come back, so they are built once.
    let keys = ranking::usage_keys(&rows);
    let Ok((counts, keys)) = tokio::task::spawn_blocking(move || {
        let counts = crate::system::db::usage::counts(&keys);
        (counts, keys)
    })
    .await
    else {
        return Vec::new();
    };
    let merged = ranking::merge_ranked(rows, &keys, &counts);
    if !merged.is_empty() || input.trim().is_empty() {
        return merged;
    }
    // No provider answered: complete the first home level, nothing deeper.
    let query = input.to_string();
    let items = tokio::task::spawn_blocking(move || crate::provider::file::home_matches(&query))
        .await
        .unwrap_or_default();
    produced(PLUGIN_ID, items)
}

type RankedRow = (Rank, u32, Produced);

fn append_ranked(rows: &mut Vec<RankedRow>, at: usize, meta: &Meta, answered: Ranked) {
    let fallback = find_icon_spec(&meta.icon);
    rows.extend(answered.into_iter().map(|(rank, mut item)| {
        fill_icon(&fallback, &mut item);
        (
            rank,
            at as u32,
            Produced {
                plugin: meta.id.to_string(),
                item,
            },
        )
    }));
}

/// Tag every row with the plugin that produced it.
fn produced(plugin: &str, items: Vec<ResultItem>) -> Vec<Produced> {
    items
        .into_iter()
        .map(|item| Produced {
            plugin: plugin.to_string(),
            item,
        })
        .collect()
}

/// A row a provider left iconless takes the provider's identity icon.
fn fill_icon(fallback: &Option<String>, item: &mut ResultItem) {
    if item.icon.as_deref().is_none_or(str::is_empty) {
        item.icon.clone_from(fallback);
    }
}

/// Rows a provider left iconless take its identity icon, so no placeholder ever
/// reaches the shell; running before `decorate`, the history stores the fill.
fn fill_icons(meta_icon: &str, mut items: Vec<ResultItem>) -> Vec<ResultItem> {
    let fallback = find_icon_spec(meta_icon);
    for item in &mut items {
        fill_icon(&fallback, item);
    }
    items
}

/// A plugin's `?` help line: how to reach it, what it does, and the action its
/// `Enter` runs when the user has remembered one.
fn help_summary(usage: &str, ready: &str, default: Option<&str>) -> String {
    match default {
        Some(action) => t!(
            "help.line_default",
            usage = usage,
            ready = ready,
            action = action
        )
        .to_string(),
        None => t!("help.line", usage = usage, ready = ready).to_string(),
    }
}

/// A plugin's identity card, also its `?` help row and empty default view.
fn identity_card(meta: &Meta, summary: String) -> ResultItem {
    ResultItem {
        title: meta.name.clone(),
        summary: Some(summary),
        on_click: None,
        icon: find_icon_spec(&meta.icon).or_else(|| Some(String::new())),
        icon_shape: None,
        preview: None,
        actions: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::scheduler::{DEFAULT_DEADLINE, DEFAULT_HOST_CONCURRENCY};
    use super::*;
    use crate::plugin::registry::EntryKind;
    use crate::plugin::{Plugin, item};
    use crate::wire::{Action, ActionItem};
    use std::collections::HashMap;
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::time::Instant;

    struct DelayedPlugin {
        meta: Meta,
        delay: Duration,
    }

    impl Plugin for DelayedPlugin {
        fn meta(&self) -> &Meta {
            &self.meta
        }

        fn search(
            &self,
            query: &str,
            _: &str,
        ) -> Pin<Box<dyn Future<Output = anyhow::Result<Vec<ResultItem>>> + Send + '_>> {
            let query = query.to_owned();
            Box::pin(async move {
                tokio::time::sleep(self.delay).await;
                Ok(vec![item(&self.meta.name, run(&query))])
            })
        }

        fn actions(&self, _: &ResultItem) -> Vec<ActionItem> {
            vec![ActionItem {
                title: self.meta.name.clone(),
                action: Some(run(&self.meta.name)),
                children: Vec::new(),
                icon: None,
                id: Some("details".into()),
                plugin: None,
                default: false,
            }]
        }
    }

    fn delayed(id: &'static str, delay_ms: u64, kind: EntryKind) -> Entry {
        test_entry(id, id, delay_ms, kind)
    }

    fn test_entry(id: &'static str, name: &str, delay_ms: u64, kind: EntryKind) -> Entry {
        Entry {
            plugin: Arc::new(DelayedPlugin {
                meta: Meta {
                    id: id.into(),
                    name: name.to_string(),
                    icon: "builtin:app".into(),
                    ready: String::new(),
                },
                delay: Duration::from_millis(delay_ms),
            }),
            keyword: String::new(),
            kind,
            pending: None,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn only_a_claimed_keyword_strips_the_first_word() {
        let mut owner = delayed("owner", 0, EntryKind::External);
        owner.keyword = "k".into();
        let entries = [owner, delayed("default", 0, EntryKind::External)];

        for input in ["k", "foo bar", "foo ", " k query", "k\tquery"] {
            let Route::Default(text) = Route::parse(input).resolve(&entries) else {
                panic!("expected a default search for {input:?}");
            };
            let rows = scheduler::collect(&entries, text).await;
            assert_eq!(rows[0].2.item.on_click, Some(run(input)));
        }
        let rows = dispatch_snapshot(&entries, Route::parse("k   foo bar  "), None, async {
            HashMap::new()
        })
        .await;
        assert_eq!(rows[0].on_click, Some(run("foo bar")));
        let rows =
            dispatch_snapshot(&entries, Route::parse("k "), None, async { HashMap::new() }).await;
        assert_eq!(rows[0].title, "owner");
        assert!(rows[0].on_click.is_none());
    }

    #[test]
    fn help_takes_precedence_over_a_keyword() {
        assert_eq!(Route::parse("  ?  "), Route::Help);
        assert_eq!(Route::parse("? "), Route::Help);
        assert_eq!(
            Route::parse("? more").resolve(&[]),
            Route::Default("? more")
        );
    }

    #[tokio::test]
    async fn help_uses_the_dispatch_defaults_for_each_plugin() {
        let entries = [
            delayed("first", 0, EntryKind::Builtin),
            delayed("second", 0, EntryKind::External),
        ];
        let rows = dispatch_snapshot(&entries, Route::Help, None, async {
            HashMap::from([("second".into(), "remembered-action".into())])
        })
        .await;

        assert_eq!(rows.len(), 2);
        assert!(
            !rows[0]
                .summary
                .as_deref()
                .unwrap()
                .contains("remembered-action")
        );
        assert!(
            rows[1]
                .summary
                .as_deref()
                .unwrap()
                .contains("remembered-action")
        );
        assert!(
            rows.iter()
                .all(|row| row.on_click.is_none() && row.actions.is_empty())
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_reload_between_search_and_decoration_only_affects_the_next_query() {
        let version = |name: &str| -> Arc<[Entry]> {
            let mut entry = test_entry("same-id", name, 1, EntryKind::Builtin);
            entry.keyword = "k".into();
            Arc::from([entry])
        };
        let registry = tokio::sync::RwLock::new(version("old"));
        let check = |rows: Vec<ResultItem>, name: &str| {
            assert_eq!(rows[0].title, name);
            let details = rows[0]
                .actions
                .iter()
                .find(|action| action.id.as_deref() == Some("details"))
                .unwrap();
            assert_eq!(details.action, Some(run(name)));
        };

        let entries = Arc::clone(&*registry.read().await);
        let reload = async {
            *registry.try_write().unwrap() = version("new");
            HashMap::new()
        };
        check(
            dispatch_snapshot(&entries, Route::parse("k query"), None, reload).await,
            "old",
        );

        let entries = Arc::clone(&*registry.read().await);
        check(
            dispatch_snapshot(&entries, Route::parse("k query"), None, async {
                HashMap::new()
            })
            .await,
            "new",
        );
    }

    fn merged_titles(rows: Vec<RankedRow>) -> Vec<String> {
        let keys = ranking::usage_keys(&rows);
        ranking::merge_ranked(rows, &keys, &HashMap::new())
            .into_iter()
            .map(|row| row.item.title)
            .collect()
    }

    #[tokio::test(start_paused = true)]
    async fn slow_hosts_share_the_deadline_and_fast_hosts_keep_registry_order() {
        let entries = [
            delayed("stall-a", 500, EntryKind::External),
            delayed("first", 100, EntryKind::External),
            delayed("stall-b", 500, EntryKind::External),
            delayed("second", 10, EntryKind::External),
        ];
        let start = Instant::now();
        let rows = scheduler::collect(&entries, "query").await;
        assert_eq!(start.elapsed(), DEFAULT_DEADLINE);
        assert_eq!(merged_titles(rows), ["first", "second"]);
    }

    #[tokio::test(start_paused = true)]
    async fn only_external_hosts_are_limited_by_the_shared_deadline() {
        let entries = [
            delayed("fast", 100, EntryKind::External),
            delayed("builtin", 400, EntryKind::Builtin),
            delayed("late", 300, EntryKind::External),
        ];
        let start = Instant::now();
        let rows = scheduler::collect(&entries, "query").await;
        assert_eq!(start.elapsed(), Duration::from_millis(400));
        assert_eq!(merged_titles(rows), ["fast", "builtin"]);
    }

    #[tokio::test(start_paused = true)]
    async fn plugins_in_one_resident_slot_run_in_registry_order() {
        let entries = [
            delayed("first", 150, EntryKind::Resident("shared".into())),
            delayed("second", 120, EntryKind::Resident("shared".into())),
            delayed("other", 120, EntryKind::Resident("independent".into())),
        ];
        let start = Instant::now();
        let rows = scheduler::collect(&entries, "query").await;
        assert_eq!(start.elapsed(), DEFAULT_DEADLINE);
        assert_eq!(merged_titles(rows), ["first", "other"]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_queued_host_cannot_start_after_the_deadline() {
        let mut entries: Vec<_> = (0..DEFAULT_HOST_CONCURRENCY)
            .map(|_| delayed("stall", 500, EntryKind::External))
            .collect();
        entries.push(delayed("queued", 0, EntryKind::External));

        let start = Instant::now();
        assert!(scheduler::collect(&entries, "query").await.is_empty());
        assert_eq!(start.elapsed(), DEFAULT_DEADLINE);
    }

    fn run(cmd: &str) -> Action {
        Action::Run {
            cmd: cmd.to_string(),
        }
    }

    #[test]
    fn the_help_line_names_a_remembered_default_action() {
        let usage = || "f <query>".to_string();
        let plain = help_summary(&usage(), "Search files by name or path", None);
        assert!(plain.contains("f <query>"));
        assert!(plain.contains("Search files by name or path"));

        let marked = help_summary(&usage(), "Search files by name or path", Some("terminal"));
        assert!(marked.contains("terminal"), "{marked}");
        assert!(marked.len() > plain.len());
    }

    #[test]
    fn rows_without_an_icon_take_the_plugin_identity_icon() {
        let mut items = vec![item("blank", run("blank")), item("kept", run("kept"))];
        items[0].icon = Some(String::new());
        items[1].icon = Some("/tmp/kept.svg".into());

        let filled = fill_icons("utilities-terminal", items);
        assert_eq!(
            filled[0].icon,
            find_icon_spec("utilities-terminal"),
            "an empty spec is a miss, not an icon"
        );
        assert_eq!(filled[1].icon.as_deref(), Some("/tmp/kept.svg"));
    }
}
