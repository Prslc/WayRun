use std::time::Duration;

use tokio::io::{self, AsyncBufReadExt, BufReader};
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio::time::{Instant, timeout_at};

use crate::protocol;
use crate::rpc::{self, Search};
use crate::watchers;

const COMMAND_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);
const OUTPUT_DRAIN_GRACE: Duration = Duration::from_millis(250);

/// Serve the JSON-RPC protocol until stdin closes. `protocol` owns the transport,
/// `rpc` the method table; this owns the writer, watchers, search worker and loop.
pub async fn serve() -> (io::Result<()>, Instant) {
    let (tx, rx) = mpsc::channel::<String>(32);
    let writer = protocol::spawn_writer(rx);
    let notify = {
        let tx = tx.clone();
        move |path: &str| {
            if let Ok(line) = serde_json::to_string(&protocol::image_ready_notification(path)) {
                let _ = tx.blocking_send(line);
            }
        }
    };
    crate::system::icon::start_remote(notify);

    protocol::emit(&tx, &protocol::theme_notification()).await;

    // Hold the watchers for the core's lifetime: dropping them stops live theme
    // and plugin-registry updates.
    let _theme_watcher = watchers::watch_theme(&tx);

    let _config_watcher = watchers::watch_config();

    let _plugins_watcher = watchers::watch_plugins();

    // The host watcher lives in `watchers`, so a config reload can replace its set.
    watchers::rewatch_hosts();

    let mut reader = BufReader::new(io::stdin()).lines();
    let search = Search::spawn(tx.clone());
    let mut pending = JoinSet::new();

    let input = loop {
        match reader.next_line().await {
            Ok(Some(line)) => rpc::handle(&line, &tx, &search, &mut pending).await,
            Ok(None) => break Ok(()),
            Err(error) => break Err(error),
        }
    };

    let command_deadline = Instant::now() + COMMAND_DRAIN_TIMEOUT;
    let shutdown_deadline = command_deadline + OUTPUT_DRAIN_GRACE;
    search.cancel();
    drain_commands(&mut pending, command_deadline).await;
    let _ = timeout_at(shutdown_deadline, async {
        pending.shutdown().await;
        let _ = tx.send(protocol::DRAIN.to_string()).await;
        let _ = writer.await;
    })
    .await;

    (input, shutdown_deadline)
}

async fn drain_commands(pending: &mut JoinSet<()>, deadline: Instant) {
    let _ = timeout_at(deadline, async {
        while pending.join_next().await.is_some() {}
    })
    .await;
    pending.abort_all();
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::time::sleep;

    #[tokio::test(start_paused = true)]
    async fn commands_share_one_deadline_and_earlier_replies_survive() {
        let start = Instant::now();
        let (tx, mut rx) = mpsc::channel(4);
        let mut commands = JoinSet::new();
        for seconds in [8, 1, 12] {
            let tx = tx.clone();
            commands.spawn(async move {
                sleep(Duration::from_secs(seconds)).await;
                tx.send(seconds).await.unwrap();
            });
        }

        drain_commands(&mut commands, start + COMMAND_DRAIN_TIMEOUT).await;
        assert_eq!(start.elapsed(), COMMAND_DRAIN_TIMEOUT);
        while let Some(command) = commands.join_next().await {
            assert!(command.unwrap_err().is_cancelled());
        }
        assert_eq!(rx.try_recv().unwrap(), 1);
        assert!(rx.try_recv().is_err());
    }
}
