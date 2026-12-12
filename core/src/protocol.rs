use std::io;
use std::io::Write as _;
use std::thread;

use tokio::sync::{mpsc, oneshot};

use crate::system;
use crate::wire::{ResultItem, RpcNotification, SearchResults, ThemeConfig};

/// Serialize `payload` onto the stdout stream owned by [`spawn_writer`].
pub async fn emit(tx: &mpsc::Sender<String>, payload: &impl serde::Serialize) {
    if let Ok(json) = serde_json::to_string(payload) {
        let _ = tx.send(json).await;
    }
}

/// The `theme` notification, shared with the file watcher's live re-emit.
pub fn theme_notification() -> RpcNotification<ThemeConfig> {
    RpcNotification::new("theme", system::theme::load_theme())
}

pub async fn emit_results(
    tx: &mpsc::Sender<String>,
    search_id: Option<u64>,
    items: &[ResultItem],
    final_payload: bool,
) {
    let method = if final_payload {
        "results"
    } else {
        "results_partial"
    };
    // Legacy streaming callers receive an array, while callers that send a
    // search ID can distinguish replies already queued before a cancellation.
    match search_id {
        Some(search_id) => {
            let params = SearchResults { search_id, items };
            emit(tx, &RpcNotification::new(method, params)).await;
        }
        None => emit(tx, &RpcNotification::new(method, items)).await,
    }
}

#[derive(serde::Serialize)]
pub struct ImageReady<'a> {
    pub path: &'a str,
}

/// A background image fetch landed; the shell drops its cached miss for `path`.
pub fn image_ready_notification(path: &str) -> RpcNotification<ImageReady<'_>> {
    RpcNotification::new("image_ready", ImageReady { path })
}

/// Drain sentinel: the writer flushes and returns. The watchers hold sender
/// clones for the process lifetime, so the read loop must send it explicitly.
pub(super) const DRAIN: &str = "\0";

/// Own stdout for the process lifetime: one channel, so no two producers
/// interleave. A plain thread, because it must outlive the runtime to flush.
pub(super) fn spawn_writer(mut rx: mpsc::Receiver<String>) -> oneshot::Receiver<()> {
    let (done, stopped) = oneshot::channel();
    thread::spawn(move || {
        let mut stdout = io::stdout();
        while let Some(json) = rx.blocking_recv() {
            if json == DRAIN {
                break;
            }
            if stdout.write_all(json.as_bytes()).is_err() || stdout.write_all(b"\n").is_err() {
                break;
            }
            let _ = stdout.flush();
        }
        let _ = done.send(());
    });
    stopped
}
