use std::collections::HashMap;
use std::io;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::{Instant, timeout_at};

use super::host::{self, Frame};

/// A host with no calls for this long is dropped and the next call pays a
/// fresh spawn; the file index holds its map for the same window.
const IDLE: Duration = Duration::from_secs(120);

/// One `command`'s host: the process kept across calls, plus the newest call's
/// ticket, so a queued call a later one overtook is skipped instead of stacking.
struct Slot {
    ticket: AtomicU64,
    /// A watched file changed: the next call drops the process that loaded it.
    stale: AtomicBool,
    host: tokio::sync::Mutex<Option<Host>>,
}

type Partial = Box<dyn FnMut(Vec<Value>) + Send>;

/// The one exchange in flight: its reply channel and the partial sink the
/// reader task feeds.
struct Pending {
    id: u64,
    reply: oneshot::Sender<Value>,
    partial: Partial,
}

#[derive(Default)]
struct Reader {
    pending: Option<Pending>,
    closed: bool,
}

struct Host {
    /// Held only for its drop: `kill_on_drop` ends the process.
    _child: Child,
    stdin: ChildStdin,
    last_used: Instant,
    reader: Arc<Mutex<Reader>>,
    reader_task: JoinHandle<()>,
}

static SLOTS: LazyLock<Mutex<HashMap<String, Arc<Slot>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// One JSON-RPC round trip against `command`'s resident host, spawned on first
/// use and restarted after a crash, stall or dropped caller; `None` is no host.
pub(super) async fn call(command: &str, request: &Value, limit: Duration) -> Option<Value> {
    call_stream(command, request, limit, |_| {}).await
}

pub(super) async fn call_stream(
    command: &str,
    request: &Value,
    limit: Duration,
    partial: impl FnMut(Vec<Value>) + Send + 'static,
) -> Option<Value> {
    let id = request.get("id")?.as_u64()?;
    let deadline = Instant::now() + limit;
    ensure_reaper();
    let slot = slot_for(command);
    let ticket = slot.ticket.fetch_add(1, Ordering::SeqCst) + 1;
    let line = serde_json::to_string(request).ok()?;
    let (tx, rx) = oneshot::channel();
    let owned = Arc::clone(&slot);
    let command = command.to_string();
    // The exchange runs detached, so a dropped caller (a superseded search) is
    // seen and its host killed instead of leaving an unread reply for the next.
    tokio::spawn(async move {
        let mut tx = tx;
        let mut guard = tokio::select! {
            _ = tx.closed() => return,
            acquired = timeout_at(deadline, owned.host.lock()) => {
                let Ok(guard) = acquired else {
                    let _ = tx.send(None);
                    return;
                };
                guard
            }
        };
        if owned.ticket.load(Ordering::SeqCst) != ticket
            || tx.is_closed()
            || Instant::now() >= deadline
        {
            let _ = tx.send(None);
            return;
        }
        if owned.stale.swap(false, Ordering::SeqCst) {
            *guard = None;
        }
        let exchange = async {
            let host = match guard.as_mut() {
                Some(host) => host,
                None => match spawn(&command).await {
                    Ok(host) => guard.insert(host),
                    Err(error) => return Outcome::Io(error),
                },
            };
            host.exchange(id, &line, Box::new(partial)).await
        };
        let outcome = tokio::select! {
            _ = tx.closed() => Outcome::CallerGone,
            outcome = timeout_at(deadline, exchange) => outcome.unwrap_or(Outcome::Timeout),
        };
        if let Outcome::Reply(reply) = outcome {
            if let Some(host) = guard.as_mut() {
                host.last_used = Instant::now();
            }
            let _ = tx.send(Some(reply));
            return;
        }
        *guard = None;
        match outcome {
            Outcome::Reply(_) | Outcome::CallerGone => {}
            Outcome::HostGone => {
                eprintln!("wayrun-core: resident host {command} closed its pipe");
            }
            Outcome::Io(error) if error.kind() != io::ErrorKind::NotFound => {
                eprintln!("wayrun-core: resident host {command} failed: {error}");
            }
            Outcome::Io(_) => {}
            Outcome::Timeout => {
                eprintln!(
                    "wayrun-core: resident host {command} overran {}ms and was killed",
                    limit.as_millis()
                );
            }
        }
        let _ = tx.send(None);
    });
    rx.await.ok().flatten()
}

enum Outcome {
    Reply(Value),
    /// The caller dropped its receiver; nobody will read a reply.
    CallerGone,
    /// The reply channel closed: the reader task saw the host's pipe end.
    HostGone,
    Timeout,
    Io(io::Error),
}

async fn spawn(command: &str) -> io::Result<Host> {
    let mut child = host::spawn(command).await?;
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| io::Error::other("no stdin pipe"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("no stdout pipe"))?;
    let reader = Arc::new(Mutex::new(Reader::default()));
    let reader_task = tokio::spawn(read_lines(
        BufReader::new(stdout).lines(),
        Arc::clone(&reader),
    ));
    Ok(Host {
        _child: child,
        stdin,
        last_used: Instant::now(),
        reader,
        reader_task,
    })
}

async fn read_lines(mut lines: Lines<BufReader<ChildStdout>>, reader: Arc<Mutex<Reader>>) {
    while let Ok(Some(line)) = lines.next_line().await {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&line) else {
            continue;
        };
        let mut state = reader.lock().unwrap_or_else(|error| error.into_inner());
        let Some(pending) = state.pending.as_mut() else {
            continue;
        };
        match host::reply_frame(value, pending.id) {
            Some(Frame::Reply(reply)) => {
                let pending = state
                    .pending
                    .take()
                    .expect("the frame matched a pending call");
                let _ = pending.reply.send(reply);
            }
            Some(Frame::Partial(rows)) => (pending.partial)(rows),
            None => {}
        }
    }
    let mut state = reader.lock().unwrap_or_else(|error| error.into_inner());
    state.closed = true;
    state.pending = None;
}

impl Host {
    async fn exchange(&mut self, id: u64, line: &str, partial: Partial) -> Outcome {
        let (reply, result) = oneshot::channel();
        {
            let mut reader = self
                .reader
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if reader.closed {
                return Outcome::HostGone;
            }
            reader.pending = Some(Pending { id, reply, partial });
        }
        if let Err(error) = self.send(line).await {
            return Outcome::Io(error);
        }
        match result.await {
            Ok(reply) => Outcome::Reply(reply),
            Err(_) => Outcome::HostGone,
        }
    }

    async fn send(&mut self, line: &str) -> io::Result<()> {
        self.stdin.write_all(line.as_bytes()).await?;
        self.stdin.write_all(b"\n").await?;
        self.stdin.flush().await
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        self.reader_task.abort();
    }
}

fn slot_for(command: &str) -> Arc<Slot> {
    let mut slots = SLOTS.lock().unwrap_or_else(|error| error.into_inner());
    Arc::clone(slots.entry(command.to_string()).or_insert_with(|| {
        Arc::new(Slot {
            ticket: AtomicU64::new(0),
            stale: AtomicBool::new(false),
            host: tokio::sync::Mutex::new(None),
        })
    }))
}

fn ensure_reaper() {
    static REAPER: OnceLock<()> = OnceLock::new();
    REAPER.get_or_init(|| {
        tokio::spawn(async {
            loop {
                tokio::time::sleep(IDLE).await;
                reap(IDLE, None);
            }
        });
    });
}

/// Drop every resident host now: a dismissal ends the session, so a host only
/// the session kept warm goes with it.
pub(crate) fn reap_all() {
    reap(Duration::ZERO, None);
}

/// Drop `command`'s host now; one busy with a call is marked so its next call
/// starts from the new script instead.
pub(crate) fn reap_command(command: &str) {
    {
        let slots = SLOTS.lock().unwrap_or_else(|error| error.into_inner());
        if let Some(slot) = slots.get(command) {
            slot.stale.store(true, Ordering::SeqCst);
        }
    }
    reap(Duration::ZERO, Some(command));
}

/// Kill the hosts idle past `idle` and forget the slots whose host is gone;
/// `try_lock` skips a busy slot, and `only` narrows the sweep to one command.
fn reap(idle: Duration, only: Option<&str>) {
    let mut slots = SLOTS.lock().unwrap_or_else(|error| error.into_inner());
    slots.retain(|command, slot| {
        if only.is_some_and(|wanted| wanted != command) {
            return true;
        }
        let Ok(mut guard) = slot.host.try_lock() else {
            return true;
        };
        match guard.as_ref() {
            Some(host) if host.last_used.elapsed() < idle => true,
            Some(_) => {
                *guard = None;
                true
            }
            None => false,
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::Path;

    // Functional tests, not latency tests: the suite runs in parallel with
    // process spawns of its own, so a call gets a load-tolerant deadline.
    const LIMIT: Duration = Duration::from_secs(5);

    /// The tests share the process-global slots and reaper; serialize them.
    static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    fn script(dir: &tempfile::TempDir, name: &str, body: &str) -> String {
        use std::io::Write;
        use std::os::unix::fs::PermissionsExt;
        let path = dir.path().join(name);
        let mut file = fs::File::create(&path).unwrap();
        file.write_all(body.as_bytes()).unwrap();
        drop(file);
        let mut perms = fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&path, perms).unwrap();
        path.display().to_string()
    }

    fn request() -> serde_json::Value {
        serde_json::json!({"jsonrpc": "2.0", "method": "ping", "id": 1})
    }

    /// A counting host: one `start` line per process, one reply per request.
    fn echo_host(dir: &tempfile::TempDir, counter: &Path) -> String {
        script(
            dir,
            "echo.sh",
            &format!(
                "#!/bin/sh\necho start >> {}\nwhile IFS= read -r line; do printf '%s\\n' '{{\"jsonrpc\":\"2.0\",\"result\":\"pong\",\"id\":1}}'; done\n",
                counter.display()
            ),
        )
    }

    fn starts(counter: &Path) -> usize {
        fs::read_to_string(counter).unwrap().lines().count()
    }

    #[tokio::test]
    async fn a_resident_host_serves_many_calls_from_one_process() {
        let _serial = SERIAL.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let counter = dir.path().join("starts");
        let command = echo_host(&dir, &counter);
        for _ in 0..3 {
            let reply = call(&command, &request(), LIMIT).await.unwrap();
            assert_eq!(reply["result"], "pong");
        }
        assert_eq!(starts(&counter), 1, "one process serves every call");
    }

    #[tokio::test]
    async fn a_stalled_host_is_killed_and_the_next_call_restarts_it() {
        let _serial = SERIAL.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let counter = dir.path().join("starts");
        let command = script(
            &dir,
            "stall.sh",
            &format!(
                "#!/bin/sh\necho start >> {}\ncat >/dev/null\nsleep 600\n",
                counter.display()
            ),
        );
        // Wide enough that a loaded machine still lets the script write its
        // start line before the deadline kills it.
        let limit = Duration::from_secs(2);
        assert!(call(&command, &request(), limit).await.is_none());
        assert!(call(&command, &request(), limit).await.is_none());
        assert_eq!(starts(&counter), 2, "the stalled host was replaced");
    }

    #[tokio::test]
    async fn a_reaped_command_starts_a_fresh_host() {
        let _serial = SERIAL.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let counter = dir.path().join("starts");
        let command = echo_host(&dir, &counter);
        assert!(call(&command, &request(), LIMIT).await.is_some());
        assert_eq!(starts(&counter), 1);

        reap_command(&command);
        assert!(call(&command, &request(), LIMIT).await.is_some());
        assert_eq!(starts(&counter), 2, "the reaped host was replaced");
    }

    #[tokio::test]
    async fn a_dead_host_is_restarted_on_the_next_call() {
        let _serial = SERIAL.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let counter = dir.path().join("starts");
        let command = script(
            &dir,
            "once.sh",
            &format!(
                "#!/bin/sh\necho start >> {}\nIFS= read -r line\nprintf '%s\\n' '{{\"jsonrpc\":\"2.0\",\"result\":\"pong\",\"id\":1}}'\n",
                counter.display()
            ),
        );
        assert!(call(&command, &request(), LIMIT).await.is_some());
        assert!(
            call(&command, &request(), LIMIT).await.is_none(),
            "the pipe is closed"
        );
        assert!(
            call(&command, &request(), LIMIT).await.is_some(),
            "restarted"
        );
        assert_eq!(starts(&counter), 2);
    }

    #[tokio::test]
    async fn a_queued_call_a_later_one_overtook_is_skipped() {
        let _serial = SERIAL.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let served = dir.path().join("served");
        let command = script(
            &dir,
            "slow.sh",
            &format!(
                "#!/bin/sh\nwhile IFS= read -r line; do echo x >> {}; sleep 0.3; printf '%s\\n' '{{\"jsonrpc\":\"2.0\",\"result\":\"pong\",\"id\":1}}'; done\n",
                served.display()
            ),
        );
        let limit = LIMIT;
        let slot = slot_for(&command);
        let first = tokio::spawn({
            let command = command.clone();
            async move { call(&command, &request(), limit).await }
        });
        // Wait until the first call is inside the host, so the next two queue.
        for _ in 0..200 {
            if fs::read_to_string(&served).is_ok_and(|text| !text.is_empty()) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let taken = slot.ticket.load(Ordering::SeqCst);
        let second = tokio::spawn({
            let command = command.clone();
            async move { call(&command, &request(), limit).await }
        });
        // Spawn the overtaking call only once the second took its ticket, so
        // the skip is the code's, not the scheduler's, to decide.
        for _ in 0..200 {
            if slot.ticket.load(Ordering::SeqCst) > taken {
                break;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        let third = tokio::spawn({
            let command = command.clone();
            async move { call(&command, &request(), limit).await }
        });
        assert!(first.await.unwrap().is_some());
        assert!(second.await.unwrap().is_none(), "overtaken while it waited");
        assert!(third.await.unwrap().is_some());
        assert_eq!(fs::read_to_string(&served).unwrap().lines().count(), 2);
    }

    #[tokio::test]
    async fn dismiss_reaps_every_host() {
        let _serial = SERIAL.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let counter = dir.path().join("starts");
        let command = echo_host(&dir, &counter);
        assert!(call(&command, &request(), LIMIT).await.is_some());
        // The exchange task releases the slot a beat after it replies.
        for _ in 0..200 {
            reap_all();
            if !SLOTS.lock().unwrap().contains_key(&command) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            !SLOTS.lock().unwrap().contains_key(&command),
            "the host is gone"
        );
        assert!(
            call(&command, &request(), LIMIT).await.is_some(),
            "restarted"
        );
        assert_eq!(starts(&counter), 2);
    }

    #[tokio::test]
    async fn an_idle_host_is_reaped_and_its_slot_forgotten() {
        let _serial = SERIAL.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let counter = dir.path().join("starts");
        let command = echo_host(&dir, &counter);
        assert!(call(&command, &request(), LIMIT).await.is_some());
        reap(Duration::ZERO, Some(&command));
        assert!(
            call(&command, &request(), LIMIT).await.is_some(),
            "restarted"
        );
        assert_eq!(starts(&counter), 2);
        // The exchange task releases the slot a beat after it replies, and a
        // sweep skips a slot a call holds; sweep until the removal lands.
        for _ in 0..200 {
            reap(Duration::ZERO, Some(&command));
            if !SLOTS.lock().unwrap().contains_key(&command) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("a dead slot is forgotten");
    }

    #[tokio::test]
    async fn a_dropped_call_replaces_its_host() {
        let _serial = SERIAL.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let counter = dir.path().join("starts");
        let command = script(
            &dir,
            "slow.sh",
            &format!(
                "#!/bin/sh\necho start >> {}\nread line\ncase \"$line\" in *slow*) sleep 10 ;; esac\nprintf '%s\\n' '{{\"jsonrpc\":\"2.0\",\"result\":\"pong\",\"id\":1}}'\n",
                counter.display()
            ),
        );
        let slow =
            serde_json::json!({"jsonrpc":"2.0","method":"search","params":{"text":"slow"},"id":1});

        let timed_out =
            tokio::time::timeout(Duration::from_millis(500), call(&command, &slow, LIMIT)).await;
        assert!(timed_out.is_err(), "the slow call did not answer");
        assert_eq!(starts(&counter), 1);

        let reply = tokio::time::timeout(Duration::from_secs(1), call(&command, &request(), LIMIT))
            .await
            .expect("a dropped call frees the host")
            .expect("the new host answers");
        assert_eq!(reply["result"], "pong");
        assert_eq!(starts(&counter), 2);
    }

    #[tokio::test]
    async fn a_resident_host_streams_partials() {
        let _serial = SERIAL.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let command = script(
            &dir,
            "stream.sh",
            r#"#!/bin/sh
while IFS= read -r line; do
    printf '%s\n' '{"jsonrpc":"2.0","result":"old","id":0}'
    printf '%s\n' '{"jsonrpc":"2.0","id":1}'
    printf '%s\n' '{"jsonrpc":"2.0","method":"partial","params":{"id":0,"rows":[{"title":"old"}]}}'
    printf '%s\n' '{"jsonrpc":"2.0","method":"partial","params":{"id":1,"rows":[{"title":"first"}]}}'
    printf '%s\n' '{"jsonrpc":"2.0","result":null,"id":1}'
done
"#,
        );
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let reply = call_stream(&command, &request(), LIMIT, move |value| {
            let _ = tx.try_send(value);
        })
        .await;
        assert!(reply.unwrap().get("result").is_some_and(Value::is_null));
        let partial = rx.try_recv().expect("the partial was forwarded");
        assert_eq!(partial[0]["title"], "first");
        assert!(rx.try_recv().is_err());

        // The same process answers the next call.
        assert!(call(&command, &request(), LIMIT).await.is_some());
    }

    #[tokio::test]
    async fn a_blocked_stdin_is_replaced_on_timeout_or_cancellation() {
        let _serial = SERIAL.lock().await;
        for cancel in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let counter = dir.path().join("starts");
            let command = script(
                &dir,
                "blocked.sh",
                &format!(
                    r#"#!/bin/sh
if [ ! -e '{counter}' ]; then
    echo start >> '{counter}'
    exec sleep 60
fi
echo start >> '{counter}'
while IFS= read -r line; do
    printf '%s\n' '{{"jsonrpc":"2.0","result":"pong","id":1}}'
done
"#,
                    counter = counter.display()
                ),
            );
            let stalled = tokio::spawn({
                let command = command.clone();
                async move {
                    let limit = if cancel {
                        LIMIT
                    } else {
                        Duration::from_millis(600)
                    };
                    let request = serde_json::json!({
                        "jsonrpc": "2.0", "method": "search", "id": 1,
                        "params": { "text": "x".repeat(2 * 1024 * 1024) },
                    });
                    call(&command, &request, limit).await
                }
            });
            tokio::time::timeout(Duration::from_secs(2), async {
                while !counter.is_file() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("the host starts");
            if cancel {
                stalled.abort();
                assert!(stalled.await.unwrap_err().is_cancelled());
            } else {
                assert!(
                    tokio::time::timeout(Duration::from_secs(2), stalled)
                        .await
                        .unwrap()
                        .unwrap()
                        .is_none()
                );
            }

            let reply = call(&command, &request(), LIMIT)
                .await
                .expect("a fresh host replies");
            assert_eq!(reply["result"], "pong");
            assert_eq!(starts(&counter), 2);
        }
    }
}
