use std::collections::VecDeque;
use std::env;
use std::io::{self, BufRead, BufReader, Write};
use std::mem;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, Weak, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use calloop::channel::{self, Channel, SyncSender};
use wayrun_core::wire::{
    Action, DefaultParams, RecordParams, ResultItem, RpcNotification, SearchQuery, SearchResults,
    ThemeConfig,
};

#[derive(Debug, Clone)]
pub enum BackendEvent {
    Theme(ThemeConfig),
    Results {
        payload: SearchResults<Vec<ResultItem>>,
        final_payload: bool,
    },
    /// A background image fetch wrote its file; the cached miss must be dropped.
    ImageReady(String),
    Reply {
        id: u64,
        error: Option<i64>,
    },
    /// Either pipe closing leaves the shell unable to complete a request.
    Disconnected,
}

const EVENT_CAPACITY: usize = 8;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(6);

pub fn event_channel() -> (SyncSender<QueuedEvent>, Channel<QueuedEvent>) {
    channel::sync_channel(EVENT_CAPACITY)
}

#[derive(Debug)]
pub struct QueuedEvent(Queued<BackendEvent>);

impl QueuedEvent {
    fn enqueue(
        partial: &mut Option<Pending<u64, BackendEvent>>,
        event: BackendEvent,
    ) -> Option<Self> {
        match &event {
            BackendEvent::Results {
                payload,
                final_payload: false,
            } => Queued::latest(partial, payload.search_id, event).map(Self),
            _ => {
                *partial = None;
                Some(Self::ordered(event))
            }
        }
    }

    fn ordered(event: BackendEvent) -> Self {
        Self(Queued::Ordered(event))
    }

    pub fn into_event(self) -> BackendEvent {
        self.0.into_inner()
    }
}

#[derive(Debug)]
enum Queued<T> {
    Ordered(T),
    Latest(Arc<Mutex<Option<T>>>),
}

struct Pending<K, T> {
    key: K,
    slot: Weak<Mutex<Option<T>>>,
}

impl<T> Queued<T> {
    fn latest<K: Eq>(tail: &mut Option<Pending<K, T>>, key: K, mut value: T) -> Option<Self> {
        if let Some(pending) = tail
            && pending.key == key
            && let Some(slot) = pending.slot.upgrade()
            && let Some(queued) = slot.lock().unwrap().as_mut()
        {
            // Drop the superseded rows after releasing the lock.
            mem::swap(queued, &mut value);
            return None;
        }

        // Only the queue owns the value, so dropping the receiver ends replacement.
        let slot = Arc::new(Mutex::new(Some(value)));
        *tail = Some(Pending {
            key,
            slot: Arc::downgrade(&slot),
        });
        Some(Self::Latest(slot))
    }

    fn into_inner(self) -> T {
        match self {
            Self::Ordered(value) => value,
            Self::Latest(slot) => slot.lock().unwrap().take().expect("queued value"),
        }
    }
}

/// A resident shell keeps the same search sequence across shows.
pub struct BackendClient {
    outbox: mpsc::Sender<Queued<String>>,
    pending_search: Option<Pending<(), String>>,
    next_search_id: u64,
    next_request_id: u64,
    pending: VecDeque<PendingRequest>,
    dismiss_pending: bool,
}

struct PendingRequest {
    id: u64,
    method: &'static str,
    deadline: Instant,
}

#[derive(Debug, PartialEq, Eq)]
pub enum RequestPoll {
    Idle,
    Wait(Duration),
    Expired(u64),
}

pub struct Requests(mpsc::Receiver<Queued<String>>);

pub fn prepare() -> (BackendClient, Requests) {
    let (outbox, requests) = mpsc::channel();
    let mut client = BackendClient {
        outbox,
        pending_search: None,
        next_search_id: 1,
        next_request_id: 1,
        pending: VecDeque::new(),
        dismiss_pending: false,
    };
    // Queue the warmup first so a real query can supersede it as soon as the core starts.
    client.search("a");
    (client, Requests(requests))
}

fn encode(method: &'static str, params: impl serde::Serialize) -> Option<String> {
    match serde_json::to_string(&RpcNotification::new(method, params)) {
        Ok(line) => Some(line),
        Err(error) => {
            eprintln!("wayrun: cannot encode {method} notification: {error}");
            None
        }
    }
}

impl BackendClient {
    fn enqueue(&self, method: &str, request: Queued<String>) -> bool {
        if self.outbox.send(request).is_err() {
            eprintln!("wayrun: cannot queue {method}: the core writer stopped");
            return false;
        }
        true
    }

    fn notify(&mut self, method: &'static str, params: impl serde::Serialize) -> bool {
        self.pending_search = None;
        encode(method, params).is_some_and(|line| self.enqueue(method, Queued::Ordered(line)))
    }

    pub fn search(&mut self, text: &str) -> Option<u64> {
        let search_id = self.next_search_id;
        self.next_search_id = search_id.wrapping_add(1);
        let query = SearchQuery {
            text,
            search_id: Some(search_id),
        };
        if text.is_empty() {
            return self.notify("search", query).then_some(search_id);
        }
        let line = encode("search", query)?;
        let request = Queued::latest(&mut self.pending_search, (), line);
        request
            .is_none_or(|request| self.enqueue("search", request))
            .then_some(search_id)
    }

    pub fn dismiss(&mut self) {
        if self.pending.is_empty() {
            self.notify("dismiss", ());
        } else {
            // Cancel the search without reaping a host about to run a command.
            self.search("");
            self.dismiss_pending = true;
        }
    }

    pub fn opened(&mut self) {
        self.dismiss_pending = false;
    }

    pub fn record(&mut self, command: &Action) {
        self.notify("record", RecordParams { on_click: command });
    }

    pub fn command(&mut self, action: &Action, now: Instant) -> bool {
        self.request("command", action, now).is_some()
    }

    pub fn set_default(
        &mut self,
        scope: &str,
        action_id: Option<&str>,
        now: Instant,
    ) -> Option<u64> {
        self.request("default", DefaultParams { scope, action_id }, now)
    }

    fn request(
        &mut self,
        method: &'static str,
        params: impl serde::Serialize,
        now: Instant,
    ) -> Option<u64> {
        self.pending_search = None;
        let id = self.next_request_id;
        let request = RpcNotification::new(method, params).with_id(id);
        let line = match serde_json::to_string(&request) {
            Ok(line) => line,
            Err(error) => {
                eprintln!("wayrun: cannot encode {method} {id}: {error}");
                return None;
            }
        };
        if !self.enqueue(method, Queued::Ordered(line)) {
            return None;
        }
        self.next_request_id = id.wrapping_add(1);
        self.pending.push_back(PendingRequest {
            id,
            method,
            deadline: now + REQUEST_TIMEOUT,
        });
        Some(id)
    }

    pub fn accept_reply(&mut self, id: u64, error: Option<i64>) -> bool {
        let Some(index) = self.pending.iter().position(|request| request.id == id) else {
            return false;
        };
        let request = self.pending.remove(index).unwrap();
        if let Some(code) = error {
            eprintln!(
                "wayrun: {} {id} failed with RPC error {code}",
                request.method
            );
        }
        true
    }

    /// All requests share a timeout duration, so the earliest deadline is first.
    pub fn poll_requests(&mut self, now: Instant) -> RequestPoll {
        if let Some(request) = self.pending.front() {
            if request.deadline > now {
                return RequestPoll::Wait(request.deadline - now);
            }
            let request = self.pending.pop_front().unwrap();
            eprintln!(
                "wayrun: {} {} timed out, outcome unknown",
                request.method, request.id
            );
            return RequestPoll::Expired(request.id);
        }
        if mem::take(&mut self.dismiss_pending) {
            self.notify("dismiss", ());
        }
        RequestPoll::Idle
    }
}

/// Spawn the core and wire the reader/writer threads: one writer owns stdin (no
/// interleaved lines), the reader reaps the child when stdout closes.
pub fn start(tx: SyncSender<QueuedEvent>, requests: Requests) {
    // Re-exec this same binary in core mode; stderr is inherited so the core's
    // warnings land in the unit's journal.
    let spawned = env::current_exe().and_then(|exe| {
        let mut command = Command::new(exe);
        command
            .arg("--core")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        // The shell pinned LANGUAGE for its own chrome; the core and the apps
        // it launches need the session's original value.
        match wayrun_core::locale::ambient_language() {
            Some(language) => command.env("LANGUAGE", language),
            None => command.env_remove("LANGUAGE"),
        };
        command.spawn()
    });

    let mut child = match spawned {
        Ok(child) => child,
        Err(error) => {
            eprintln!("wayrun: cannot start the core: {error}");
            // Startup runs on the event loop thread, before any other event can queue.
            let _ = tx.try_send(QueuedEvent::ordered(BackendEvent::Disconnected));
            return;
        }
    };

    let stdin = child.stdin.take();
    let stdout = child.stdout.take();

    if let Some(stdin) = stdin {
        let tx = tx.clone();
        thread::spawn(move || write_requests(stdin, requests, tx));
    }

    if let Some(stdout) = stdout {
        thread::spawn(move || {
            read_events(BufReader::new(stdout), tx);
            let _ = child.wait();
        });
    }
}

fn read_events(stdout: impl BufRead, tx: SyncSender<QueuedEvent>) {
    let mut partial = None;
    for line in stdout.lines() {
        let Ok(line) = line else { break };
        if let Some(event) = parse(&line)
            && let Some(queued) = QueuedEvent::enqueue(&mut partial, event)
            && tx.send(queued).is_err()
        {
            return;
        }
    }
    let _ = tx.send(QueuedEvent::ordered(BackendEvent::Disconnected));
}

fn write_requests(stdin: impl Write, requests: Requests, tx: SyncSender<QueuedEvent>) {
    if let Err(error) = drain(stdin, requests) {
        eprintln!("wayrun: cannot write to the core: {error}");
        let _ = tx.send(QueuedEvent::ordered(BackendEvent::Disconnected));
    }
}

fn drain(mut stdin: impl Write, Requests(receiver): Requests) -> io::Result<()> {
    for request in receiver {
        let line = request.into_inner();
        stdin.write_all(line.as_bytes())?;
        stdin.write_all(b"\n")?;
        stdin.flush()?;
    }
    Ok(())
}

/// A core → shell notification. Deserialized straight into its payload, so the
/// hot `results` path never builds an intermediate `Value`.
#[derive(serde::Deserialize)]
#[serde(tag = "method", content = "params", rename_all = "lowercase")]
enum Notification {
    Theme(ThemeConfig),
    Results(SearchResults<Vec<ResultItem>>),
    #[serde(rename = "results_partial")]
    ResultsPartial(SearchResults<Vec<ResultItem>>),
    #[serde(rename = "image_ready")]
    ImageReady(ImageReady),
}

#[derive(serde::Deserialize)]
struct ImageReady {
    path: String,
}

/// Parse one JSON-RPC 2.0 line into the event the shell renders; a line it does
/// not model is ignored.
fn parse(line: &str) -> Option<BackendEvent> {
    let Ok(notification) = serde_json::from_str::<Notification>(line.trim()) else {
        return parse_reply(line);
    };
    Some(match notification {
        Notification::Theme(config) => BackendEvent::Theme(config),
        Notification::Results(payload) => BackendEvent::Results {
            payload,
            final_payload: true,
        },
        Notification::ResultsPartial(payload) => BackendEvent::Results {
            payload,
            final_payload: false,
        },
        Notification::ImageReady(ready) => BackendEvent::ImageReady(ready.path),
    })
}

fn parse_reply(line: &str) -> Option<BackendEvent> {
    let reply: serde_json::Value = serde_json::from_str(line).ok()?;
    if reply["jsonrpc"] != "2.0" || reply.get("method").is_some() {
        return None;
    }
    let id = reply["id"].as_u64()?;
    let error = match (reply.get("result"), reply.get("error")) {
        (Some(result), None) if result.is_null() => None,
        (None, Some(error)) if error["message"].is_string() => Some(error["code"].as_i64()?),
        _ => return None,
    };
    Some(BackendEvent::Reply { id, error })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use std::os::unix::net::UnixStream;

    fn message(request: Queued<String>) -> Value {
        serde_json::from_str(&request.into_inner()).unwrap()
    }

    #[test]
    fn default_writes_share_command_ids_and_expire_without_replay() {
        let (mut client, Requests(requests)) = prepare();
        let now = Instant::now();
        let action = Action::Copy {
            text: "test".into(),
        };
        assert!(client.command(&action, now));
        assert_eq!(client.set_default("files", Some("open"), now), Some(2));
        assert_eq!(client.set_default("files", None, now), Some(3));
        let lines: Vec<_> = requests.try_iter().map(message).collect();
        assert_eq!(lines.len(), 4);
        assert_eq!(
            lines[2],
            json!({"jsonrpc":"2.0","id":2,"method":"default","params":{"scope":"files","action_id":"open"}})
        );
        assert_eq!(
            lines[3]["params"],
            json!({"scope":"files","action_id":null})
        );
        assert!(client.accept_reply(2, None));
        assert!(client.accept_reply(1, None));
        assert_eq!(
            client.poll_requests(now + REQUEST_TIMEOUT),
            RequestPoll::Expired(3)
        );
        assert!(!client.accept_reply(3, None));
        assert_eq!(
            client.poll_requests(now + REQUEST_TIMEOUT),
            RequestPoll::Idle
        );
        assert_eq!(requests.try_iter().count(), 0);
        drop(requests);
        assert_eq!(client.set_default("files", None, now), None);
    }

    #[test]
    fn command_replies_match_ids_across_dismissal_and_out_of_order_delivery() {
        let (mut client, Requests(requests)) = prepare();
        let now = Instant::now();
        let action = Action::Copy {
            text: "test".into(),
        };
        assert!(client.command(&action, now));
        assert!(client.command(&action, now));
        client.dismiss();
        let lines: Vec<_> = requests.try_iter().map(message).collect();
        assert_eq!(lines.len(), 4);
        assert_eq!(lines[0]["params"]["search_id"], 1);
        assert_eq!(
            lines[1],
            json!({"jsonrpc":"2.0","id":1,"method":"command","params":action})
        );
        assert_eq!(lines[2]["id"], 2);
        assert_eq!(lines[3]["params"]["text"], "");

        for line in [
            r#"{"jsonrpc":"2.0","id":2,"error":{"code":-32000,"message":"Command failed"}}"#,
            r#"{"jsonrpc":"2.0","id":2,"result":null}"#,
            r#"{"jsonrpc":"2.0","id":99,"result":null}"#,
        ] {
            let Some(BackendEvent::Reply { id, error }) = parse(line) else {
                panic!("expected a command reply");
            };
            client.accept_reply(id, error);
            assert_eq!(
                client.poll_requests(now),
                RequestPoll::Wait(REQUEST_TIMEOUT)
            );
            assert_eq!(requests.try_iter().count(), 0);
        }
        client.accept_reply(1, None);
        assert_eq!(client.poll_requests(now), RequestPoll::Idle);
        assert_eq!(message(requests.try_recv().unwrap())["method"], "dismiss");
        assert_eq!(client.poll_requests(now), RequestPoll::Idle);
        assert_eq!(requests.try_iter().count(), 0);
    }

    #[test]
    fn a_timeout_never_replays_a_command_or_dismisses_a_reopened_session() {
        let (mut client, Requests(requests)) = prepare();
        let now = Instant::now();
        let action = Action::Run {
            cmd: "example".into(),
        };
        assert!(client.command(&action, now));
        client.dismiss();
        client.opened();
        assert!(client.command(&action, now + Duration::from_secs(1)));
        let deadline = now + REQUEST_TIMEOUT;
        assert_eq!(client.poll_requests(deadline), RequestPoll::Expired(1));
        assert!(!client.accept_reply(1, None));
        assert_eq!(
            client.poll_requests(deadline),
            RequestPoll::Wait(Duration::from_secs(1))
        );
        assert_eq!(
            client.poll_requests(deadline + Duration::from_secs(1)),
            RequestPoll::Expired(2)
        );
        assert_eq!(
            client.poll_requests(deadline + Duration::from_secs(1)),
            RequestPoll::Idle
        );
        let methods: Vec<_> = requests
            .try_iter()
            .map(|r| message(r)["method"].clone())
            .collect();
        assert_eq!(methods, ["search", "command", "search", "command"]);
    }

    #[test]
    fn a_failed_enqueue_has_no_command_to_wait_for() {
        let (mut client, requests) = prepare();
        drop(requests);
        let now = Instant::now();
        assert!(!client.command(
            &Action::Copy {
                text: "test".into()
            },
            now
        ));
        assert_eq!(client.poll_requests(now), RequestPoll::Idle);
    }

    #[test]
    fn malformed_replies_cannot_finish_a_command() {
        for line in [
            r#"{"jsonrpc":"2.0","id":1}"#,
            r#"{"jsonrpc":"2.0","id":1,"result":null,"error":{"code":-1}}"#,
            r#"{"jsonrpc":"2.0","id":1,"result":true}"#,
            r#"{"jsonrpc":"2.0","id":1,"error":null}"#,
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32000}}"#,
            r#"{"jsonrpc":"1.0","id":1,"result":null}"#,
        ] {
            assert!(parse(line).is_none());
        }
    }

    #[test]
    fn a_closed_outbox_cannot_start_a_search_or_accept_cancellation() {
        let (mut client, requests) = prepare();
        drop(requests);
        assert_eq!(client.search("query"), None);
        assert_eq!(client.search(""), None);
    }

    #[test]
    fn a_broken_request_pipe_signals_disconnect_without_waiting_for_stdout() {
        let (stdin, peer) = UnixStream::pair().unwrap();
        drop(peer);
        let (client, requests) = prepare();
        drop(client);
        let (tx, events) = event_channel();
        write_requests(stdin, requests, tx);
        assert!(matches!(
            events.try_recv().unwrap().into_event(),
            BackendEvent::Disconnected
        ));
    }

    #[test]
    fn a_flush_failure_stops_the_writer_before_the_next_request() {
        struct FailedFlush(Vec<u8>);

        impl Write for FailedFlush {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.0.write(bytes)
            }

            fn flush(&mut self) -> io::Result<()> {
                Err(io::ErrorKind::BrokenPipe.into())
            }
        }

        let (mut client, requests) = prepare();
        client.dismiss();
        drop(client);
        let mut writer = FailedFlush(Vec::new());
        let (tx, events) = event_channel();
        write_requests(&mut writer, requests, tx);
        assert_eq!(writer.0.as_slice().lines().count(), 1);
        assert!(matches!(
            events.try_recv().unwrap().into_event(),
            BackendEvent::Disconnected
        ));
    }

    #[test]
    fn queued_edits_replace_the_unsent_warmup_and_each_other() {
        let (mut client, Requests(requests)) = prepare();
        for id in 2..=1001 {
            assert_eq!(client.search(&id.to_string()), Some(id));
        }
        let latest = message(requests.try_recv().unwrap());
        assert_eq!(requests.try_iter().count(), 0);
        assert_eq!(latest["params"], json!({"text": "1001", "search_id": 1001}));
    }

    #[test]
    fn edits_during_a_write_queue_one_more_search() {
        let (mut client, Requests(requests)) = prepare();
        client.search("first");
        let first = message(requests.try_recv().unwrap());
        client.search("next");
        client.search("last");
        let last = message(requests.try_recv().unwrap());
        assert_eq!(requests.try_iter().count(), 0);

        assert_eq!(first["params"], json!({"text": "first", "search_id": 2}));
        assert_eq!(last["params"], json!({"text": "last", "search_id": 4}));
    }

    #[test]
    fn search_ids_are_local_to_the_session_and_survive_dismissal() {
        let (mut first, Requests(requests)) = prepare();
        let (mut second, Requests(other)) = prepare();
        let warmup = message(requests.try_recv().unwrap());
        assert_eq!(warmup["params"], json!({"text": "a", "search_id": 1}));
        assert_eq!(first.search("x"), Some(2));
        first.dismiss();
        assert_eq!(first.search("x"), Some(3));
        assert_eq!(second.search("y"), Some(2));

        let messages: Vec<_> = requests.try_iter().map(message).collect();
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[0]["params"], json!({"text": "x", "search_id": 2}));
        assert_eq!(messages[1]["method"], "dismiss");
        assert_eq!(messages[2]["params"], json!({"text": "x", "search_id": 3}));
        assert_eq!(other.try_iter().count(), 1);
    }

    #[test]
    fn searches_never_merge_across_cancellation_or_ordered_requests() {
        let (mut client, Requests(requests)) = prepare();
        let action = Action::Run {
            cmd: "example".into(),
        };
        client.search("before");
        client.search("");
        client.search("after");
        client.dismiss();
        client.search("reopened");
        assert!(
            client
                .set_default("example", None, Instant::now())
                .is_some()
        );
        client.search("refresh");
        client.record(&action);
        client.search("recorded");
        assert!(client.command(&action, Instant::now()));
        client.search("final");

        let sequence: Vec<_> = requests
            .try_iter()
            .map(message)
            .map(|msg| {
                if msg["method"] == "search" {
                    msg["params"]["text"].clone()
                } else {
                    msg["method"].clone()
                }
            })
            .collect();
        assert_eq!(
            sequence,
            [
                "before", "", "after", "dismiss", "reopened", "default", "refresh", "record",
                "recorded", "command", "final"
            ]
        );
    }

    #[test]
    fn closing_the_client_leaves_queued_requests_in_order() {
        let (mut client, requests) = prepare();
        let action = Action::Run {
            cmd: "example".into(),
        };
        assert!(
            client
                .set_default("example", None, Instant::now())
                .is_some()
        );
        client.search("example");
        client.record(&action);
        assert!(client.command(&action, Instant::now()));
        drop(client);

        let mut output = Vec::new();
        drain(&mut output, requests).unwrap();
        let lines = String::from_utf8(output).unwrap();
        assert!(lines.ends_with('\n'));
        let messages: Vec<Value> = lines
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let methods: Vec<_> = messages
            .iter()
            .map(|msg| msg["method"].as_str().unwrap())
            .collect();
        assert_eq!(
            methods,
            ["search", "default", "search", "record", "command"]
        );
        assert_eq!(messages[3]["params"]["on_click"], messages[4]["params"]);
    }

    #[test]
    fn only_the_latest_queued_partial_precedes_the_final_result() {
        let (tx, events) = event_channel();
        let input =
            br#"{"method":"results_partial","params":{"search_id":7,"items":[{"title":"old"}]}}
{"method":"results_partial","params":{"search_id":7,"items":[{"title":"latest"}]}}
{"method":"results","params":{"search_id":7,"items":[{"title":"final"}]}}"#;
        read_events(input.as_slice(), tx);
        for (title, done) in [("latest", false), ("final", true)] {
            let BackendEvent::Results {
                payload,
                final_payload,
            } = events.try_recv().unwrap().into_event()
            else {
                panic!("expected search results");
            };
            assert_eq!(payload.search_id, 7);
            assert_eq!(payload.items[0].title, title);
            assert_eq!(final_payload, done);
        }
        assert!(matches!(
            events.try_recv().unwrap().into_event(),
            BackendEvent::Disconnected
        ));
    }

    #[test]
    fn partials_stay_on_their_side_of_query_changes_and_notifications() {
        let (tx, events) = event_channel();
        let input = br#"{"method":"results_partial","params":{"search_id":7,"items":[]}}
{"method":"results_partial","params":{"search_id":8,"items":[]}}
{"method":"image_ready","params":{"path":"/tmp/a.png"}}
{"method":"results_partial","params":{"search_id":8,"items":[]}}
{"method":"results","params":{"search_id":8,"items":[]}}
{"method":"results_partial","params":{"search_id":8,"items":[]}}"#;
        read_events(input.as_slice(), tx);
        let next = || events.try_recv().unwrap().into_event();
        let check_results = |id, done| {
            let BackendEvent::Results {
                payload,
                final_payload,
            } = next()
            else {
                panic!("expected search results");
            };
            assert_eq!((payload.search_id, final_payload), (id, done));
        };
        check_results(7, false);
        check_results(8, false);
        assert!(matches!(next(), BackendEvent::ImageReady(_)));
        check_results(8, false);
        check_results(8, true);
        check_results(8, false);
        assert!(matches!(next(), BackendEvent::Disconnected));
    }

    #[test]
    fn a_full_event_queue_delivers_the_final_result_before_exit() {
        let (tx, events) = event_channel();
        let mut pending = None;
        let mut partial = |search_id| {
            let event = BackendEvent::Results {
                payload: SearchResults {
                    search_id,
                    items: Vec::new(),
                },
                final_payload: false,
            };
            QueuedEvent::enqueue(&mut pending, event).unwrap()
        };
        for id in 0..EVENT_CAPACITY {
            tx.try_send(partial(id as u64)).unwrap();
        }
        assert!(matches!(
            tx.try_send(partial(EVENT_CAPACITY as u64)),
            Err(mpsc::TrySendError::Full(_))
        ));

        let reader = thread::spawn(move || {
            let results = br#"{"method":"results","params":{"search_id":7,"items":[]}}"#;
            read_events(results.as_slice(), tx);
        });
        for _ in 0..EVENT_CAPACITY {
            assert!(matches!(
                events.recv().unwrap().into_event(),
                BackendEvent::Results {
                    final_payload: false,
                    ..
                }
            ));
        }
        assert!(matches!(
            events.recv().unwrap().into_event(),
            BackendEvent::Results { payload, final_payload: true } if payload.search_id == 7
        ));
        assert!(matches!(
            events.recv().unwrap().into_event(),
            BackendEvent::Disconnected
        ));
        reader.join().unwrap();
    }

    #[test]
    fn the_reader_stops_consuming_stdout_when_the_event_loop_closes() {
        let (tx, events) = event_channel();
        drop(events);
        let line = r#"{"method":"image_ready","params":{"path":"/tmp/a.png"}}"#;
        let input = format!("{line}\n{line}\n");
        let mut stdout = input.as_bytes();
        read_events(&mut stdout, tx);
        assert_eq!(stdout, format!("{line}\n").as_bytes());
    }

    #[test]
    fn parses_the_notifications_the_core_sends() {
        let theme =
            parse(r##"{"jsonrpc":"2.0","method":"theme","params":{"primary":"#fff"}}"##).unwrap();
        assert!(matches!(theme, BackendEvent::Theme(_)));

        let results = parse(r#"{"jsonrpc":"2.0","method":"results","params":{"search_id":7,"items":[{"title":"a"}]}}"#).unwrap();
        match results {
            BackendEvent::Results {
                payload,
                final_payload: true,
            } => {
                assert_eq!(payload.search_id, 7);
                assert_eq!(payload.items[0].title, "a");
            }
            other => panic!("expected results, got {other:?}"),
        }

        let partial = parse(r#"{"jsonrpc":"2.0","method":"results_partial","params":{"search_id":7,"items":[{"title":"b"}]}}"#).unwrap();
        match partial {
            BackendEvent::Results {
                payload,
                final_payload: false,
            } => {
                assert_eq!(payload.search_id, 7);
                assert_eq!(payload.items[0].title, "b");
            }
            other => panic!("expected results_partial, got {other:?}"),
        }

        let ready =
            parse(r#"{"jsonrpc":"2.0","method":"image_ready","params":{"path":"/tmp/a.png"}}"#)
                .unwrap();
        match ready {
            BackendEvent::ImageReady(path) => assert_eq!(path, "/tmp/a.png"),
            other => panic!("expected image_ready, got {other:?}"),
        }
    }

    #[test]
    fn present_nulls_do_not_reject_the_payload() {
        // Help rows carry `on_click: null`; a present `null` must not fail the
        // whole `Vec`.
        let line = r#"{"jsonrpc":"2.0","method":"results","params":{"search_id":1,"items":[{"title":"Calculator","summary":"* (default)","on_click":null,"icon":null}]}}"#;
        match parse(line).unwrap() {
            BackendEvent::Results { payload, .. } => {
                let items = payload.items;
                assert_eq!(items.len(), 1);
                assert_eq!(items[0].title, "Calculator");
                assert_eq!(items[0].on_click, None);
                assert_eq!(items[0].icon, None);
            }
            other => panic!("expected results, got {other:?}"),
        }
    }

    #[test]
    fn ignores_lines_the_shell_does_not_render() {
        assert!(parse("").is_none());
        assert!(parse("not json").is_none());
        assert!(parse(r#"{"jsonrpc":"2.0","method":"unknown","params":[]}"#).is_none());
        assert!(parse(r#"{"jsonrpc":"2.0","id":999,"result":"/x.svg"}"#).is_none());
        assert!(
            parse(r#"{"jsonrpc":"2.0","method":"results","params":[{"title":"old"}]}"#).is_none()
        );
    }
}
