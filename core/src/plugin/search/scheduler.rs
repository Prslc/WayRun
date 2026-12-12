use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use tokio::task::JoinSet;
use tokio::time::{Instant, timeout_at};

use super::{RankedRow, append_ranked};
use crate::plugin::Plugin;
use crate::plugin::registry::{Entry, EntryKind};

pub(super) const DEFAULT_DEADLINE: Duration = Duration::from_millis(250);
pub(super) const DEFAULT_HOST_CONCURRENCY: usize = 4;

/// Start the shared host deadline before polling builtins, which have no deadline.
pub(super) async fn collect(entries: &[Entry], input: &str) -> Vec<RankedRow> {
    let (external, mut rows) = tokio::join!(
        biased;
        search_default_hosts(entries, input),
        search_default_builtins(entries, input),
    );
    rows.extend(external);
    rows
}

async fn search_default_builtins(entries: &[Entry], input: &str) -> Vec<RankedRow> {
    let mut rows = Vec::new();
    for (at, entry) in entries.iter().enumerate() {
        if entry.keyword.is_empty()
            && matches!(entry.kind, EntryKind::Builtin)
            && let Ok(answered) = entry.plugin.search_ranked(input, input).await
        {
            append_ranked(&mut rows, at, entry.plugin.meta(), answered);
        }
    }
    rows
}

async fn search_default_hosts(entries: &[Entry], input: &str) -> Vec<RankedRow> {
    let deadline = Instant::now() + DEFAULT_DEADLINE;
    let mut groups: Vec<Vec<(usize, Arc<dyn Plugin>)>> = Vec::new();
    let mut resident_groups = HashMap::new();
    for (at, entry) in entries
        .iter()
        .enumerate()
        .filter(|(_, entry)| entry.keyword.is_empty())
    {
        let group = match &entry.kind {
            EntryKind::Builtin => continue,
            EntryKind::External => groups.len(),
            // Calls to one resident slot must start in order so its ticket cannot skip one.
            EntryKind::Resident(command) => *resident_groups.entry(command).or_insert(groups.len()),
        };
        if group == groups.len() {
            groups.push(Vec::new());
        }
        groups[group].push((at, Arc::clone(&entry.plugin)));
    }

    let mut groups = groups.into_iter();
    let mut active = JoinSet::new();
    let mut rows = Vec::new();
    loop {
        while active.len() < DEFAULT_HOST_CONCURRENCY && Instant::now() < deadline {
            let Some(group) = groups.next() else { break };
            let input = input.to_string();
            active.spawn(async move {
                let mut rows = Vec::new();
                for (at, plugin) in group {
                    if Instant::now() >= deadline {
                        break;
                    }
                    match timeout_at(deadline, plugin.search_ranked(&input, &input)).await {
                        Ok(Ok(answered)) => append_ranked(&mut rows, at, plugin.meta(), answered),
                        Ok(Err(_)) => continue,
                        Err(_) => break,
                    }
                }
                rows
            });
        }
        let Some(joined) = active.join_next().await else {
            break;
        };
        if let Ok(answered) = joined {
            rows.extend(answered);
        }
    }
    rows
}
