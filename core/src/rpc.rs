use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;

use crate::plugin::Emit;
use crate::protocol;
use crate::wire::{Action, DefaultParams, RecordParams, ResultItem, SearchQuery};

const PARSE_ERROR: (i64, &str) = (-32700, "Parse error");
const INVALID_REQUEST: (i64, &str) = (-32600, "Invalid Request");
const METHOD_NOT_FOUND: (i64, &str) = (-32601, "Method not found");
const INVALID_PARAMS: (i64, &str) = (-32602, "Invalid params");
const COMMAND_FAILED: (i64, &str) = (-32000, "Command failed");
const DEFAULT_FAILED: (i64, &str) = (-32001, "Cannot save default action");

async fn respond(tx: &mpsc::Sender<String>, id: Value, result: Result<Value, (i64, &str)>) {
    let payload = match result {
        Ok(result) => json!({ "jsonrpc": "2.0", "result": result, "id": id }),
        Err((code, message)) => json!({
            "jsonrpc": "2.0",
            "error": { "code": code, "message": message },
            "id": id,
        }),
    };
    protocol::emit(tx, &payload).await;
}

/// The successful reply to a request whose result is a typed payload: it is
/// serialized straight from the value, with no `Value` tree in between.
#[derive(serde::Serialize)]
struct OkReply<'a, T> {
    jsonrpc: &'static str,
    result: &'a T,
    id: Value,
}

async fn respond_ok<T: serde::Serialize>(tx: &mpsc::Sender<String>, id: Value, result: &T) {
    protocol::emit(
        tx,
        &OkReply {
            jsonrpc: "2.0",
            result,
            id,
        },
    )
    .await;
}

fn search_query(params: Option<&Value>) -> Result<Option<SearchQuery>, ()> {
    match params {
        None | Some(Value::Null) => Ok(None),
        Some(params @ Value::Object(_)) => {
            SearchQuery::deserialize(params).map(Some).map_err(|_| ())
        }
        _ => Err(()),
    }
}

fn record_param(params: Option<&Value>) -> Result<Action, ()> {
    let Some(params @ Value::Object(_)) = params else {
        return Err(());
    };
    let record: RecordParams = RecordParams::deserialize(params).map_err(|_| ())?;
    Ok(record.on_click)
}

fn default_params(params: Option<&Value>) -> Result<DefaultParams<'_>, ()> {
    let Some(params @ Value::Object(_)) = params else {
        return Err(());
    };
    DefaultParams::deserialize(params).map_err(|_| ())
}

fn command_payload(params: Option<&Value>) -> Result<Action, ()> {
    Action::deserialize(params.ok_or(())?).map_err(|_| ())
}

/// Handle one JSON-RPC 2.0 line. A line that is not valid JSON answers the
/// standard `-32700`; an invalid request object answers `-32600`.
pub async fn handle(
    line: &str,
    tx: &mpsc::Sender<String>,
    search: &Search,
    pending: &mut JoinSet<()>,
) {
    let Ok(value) = serde_json::from_str::<Value>(line) else {
        respond(tx, Value::Null, Err(PARSE_ERROR)).await;
        return;
    };

    let has_id = value.get("id").is_some();
    let id = value.get("id").cloned().unwrap_or(Value::Null);
    if value.get("jsonrpc").and_then(|v| v.as_str()) != Some("2.0") {
        respond(tx, id, Err(INVALID_REQUEST)).await;
        return;
    }
    let Some(method) = value.get("method").and_then(|v| v.as_str()) else {
        respond(tx, id, Err(INVALID_REQUEST)).await;
        return;
    };
    let params = value.get("params");

    match method {
        "search" => {
            match search_query(params) {
                Ok(Some(query)) if !query.text.is_empty() => {
                    if has_id {
                        let results = crate::plugin::dispatch(&query.text, None).await;
                        respond_ok(tx, id, &results).await;
                    } else {
                        search.request(query);
                    }
                }
                // an empty text is not a search; a cleared field cancels the
                // pending one, so its payload cannot land in an empty list
                _ => {
                    if has_id {
                        respond(tx, id, Err(INVALID_PARAMS)).await;
                    } else {
                        search.cancel();
                    }
                }
            }
        }
        "dismiss" => {
            search.cancel();
            // A dismissal ends the session, so the warm hosts go with it.
            crate::provider::resident::reap_all();
        }
        "record" => {
            let Ok(command) = record_param(params) else {
                if has_id {
                    respond(tx, id, Err(INVALID_PARAMS)).await;
                }
                return;
            };
            let _ = crate::system::db::usage::record(&command);
            if has_id {
                respond(tx, id, Ok(Value::Null)).await;
            }
        }
        "command" => {
            let Ok(command) = command_payload(params) else {
                if has_id {
                    respond(tx, id, Err(INVALID_PARAMS)).await;
                }
                return;
            };
            // Executing reaches the session bus and waits on children, so it runs
            // off the read loop; the reply then still lands for a one-shot client.
            let tx = tx.clone();
            while pending.try_join_next().is_some() {}
            pending.spawn(async move {
                // A plugin action goes to its host instead of the executor, so
                // the sandbox that raised the row is the one that commits it.
                let succeeded = match command {
                    Action::Plugin {
                        plugin,
                        action,
                        payload,
                    } => crate::plugin::run_command(&plugin, &action, payload.as_ref())
                        .await
                        .inspect_err(|error| {
                            eprintln!("wayrun-core: plugin {plugin} command {action}: {error:#}");
                        })
                        .is_ok(),
                    command => {
                        let execute = tokio::task::spawn_blocking(move || {
                            crate::system::executor::execute(&command)
                        });
                        let succeeded = matches!(execute.await, Ok(true));
                        if !succeeded {
                            eprintln!("wayrun-core: system command failed");
                        }
                        succeeded
                    }
                };
                if has_id {
                    let result = if succeeded {
                        Ok(Value::Null)
                    } else {
                        Err(COMMAND_FAILED)
                    };
                    respond(&tx, id, result).await;
                }
            });
        }
        "default" => {
            let Ok(DefaultParams { scope, action_id }) = default_params(params) else {
                if has_id {
                    respond(tx, id, Err(INVALID_PARAMS)).await;
                }
                return;
            };
            let saved = match action_id {
                Some(action_id) => crate::system::db::defaults::set(scope, action_id),
                None => crate::system::db::defaults::clear(scope),
            };
            let result = saved.map(|()| Value::Null).map_err(|error| {
                eprintln!("wayrun-core: cannot save default action: {error:#}");
                DEFAULT_FAILED
            });
            if has_id {
                respond(tx, id, result).await;
            }
        }
        "list_plugins" => {
            let plugins: Vec<Value> = crate::plugin::list_plugins()
                .await
                .into_iter()
                .map(|(pid, name, icon, keyword, enabled)| {
                    json!({
                        "id": pid,
                        "name": name,
                        "icon": icon,
                        "keyword": keyword,
                        "enabled": enabled,
                    })
                })
                .collect();
            if has_id {
                respond(tx, id, Ok(json!(plugins))).await;
            }
        }
        "theme" => {
            let theme = crate::system::theme::load_theme();
            if has_id {
                respond_ok(tx, id, &theme).await;
            }
        }
        "ping" => {
            if has_id {
                respond(tx, id, Ok(json!("pong"))).await;
            }
        }
        _ => {
            if has_id {
                respond(tx, id, Err(METHOD_NOT_FOUND)).await;
            }
        }
    }
}

/// The streaming worker aborts a dispatch superseded by a newer request. The
/// search ID lets the caller discard results that already left the worker.
pub struct Search {
    request: watch::Sender<Option<SearchQuery>>,
}

impl Search {
    /// Start the session's worker; it exits when the returned `Search` drops.
    pub fn spawn(tx: mpsc::Sender<String>) -> Self {
        let (request, rx) = watch::channel(None);
        tokio::spawn(run_worker(rx, tx, |query, emit| async move {
            crate::plugin::dispatch(&query, emit).await
        }));
        Self { request }
    }

    /// Queue a query, superseding anything pending.
    fn request(&self, query: SearchQuery) {
        self.request.send_replace(Some(query));
    }

    /// Drop the pending request, so a payload still in flight is not emitted.
    pub fn cancel(&self) {
        self.request.send_replace(None);
        crate::system::icon::remote_supersede();
    }
}

/// Run one dispatch at a time and forward its snapshots until it is superseded.
async fn run_worker<F, Fut>(
    mut rx: watch::Receiver<Option<SearchQuery>>,
    tx: mpsc::Sender<String>,
    dispatch: F,
) where
    F: Fn(String, Option<Emit>) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Vec<ResultItem>> + Send + 'static,
{
    let dispatch = Arc::new(dispatch);
    while rx.changed().await.is_ok() {
        let Some(mut query) = rx.borrow_and_update().clone() else {
            continue;
        };
        'next: loop {
            // Each query gets its own task: a panicking provider must not
            // silence the worker that answers every later search.
            let (partial_tx, mut partial_rx) = mpsc::channel(8);
            let dispatch = Arc::clone(&dispatch);
            let mut task = tokio::spawn({
                let query = query.text.clone();
                async move { dispatch(query, Some(partial_tx)).await }
            });
            loop {
                tokio::select! {
                    joined = &mut task => {
                        let results = match joined {
                            Ok(results) => {
                                // A payload emitted just before the task ended still shows.
                                while !rx.has_changed().unwrap_or(true) {
                                    let Ok(rows) = partial_rx.try_recv() else { break };
                                    protocol::emit_results(&tx, query.search_id, &rows, false).await;
                                }
                                results
                            }
                            // A failed dispatch must release the shell's pending search.
                            Err(_) if query.search_id.is_some() => Vec::new(),
                            Err(_) => break 'next,
                        };
                        if !rx.has_changed().unwrap_or(true) {
                            protocol::emit_results(&tx, query.search_id, &results, true).await;
                        }
                        break 'next;
                    }
                    Some(rows) = partial_rx.recv() => {
                        if !rx.has_changed().unwrap_or(true) {
                            protocol::emit_results(&tx, query.search_id, &rows, false).await;
                        }
                    }
                    changed = rx.changed() => {
                        // The stale dispatch must not keep spending a host's time;
                        // aborting drops a forked host along with its future.
                        task.abort();
                        if changed.is_err() {
                            return;
                        }
                        let Some(next) = rx.borrow_and_update().clone() else {
                            break 'next;
                        };
                        query = next;
                        break;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::sync::mpsc;

    /// Returns the messages emitted while one line is handled.
    async fn run(line: &str) -> Vec<String> {
        let (tx, mut rx) = mpsc::channel::<String>(32);
        let search = Search::spawn(tx.clone());
        let mut pending = JoinSet::new();
        handle(line, &tx, &search, &mut pending).await;
        while pending.join_next().await.is_some() {}
        let mut msgs = Vec::new();
        while let Ok(m) = rx.try_recv() {
            msgs.push(m);
        }
        msgs
    }

    #[tokio::test]
    async fn ping_returns_pong_with_id() {
        let msgs = run(r#"{"jsonrpc":"2.0","method":"ping","id":1}"#).await;
        assert_eq!(msgs.len(), 1);
        let v: Value = serde_json::from_str(&msgs[0]).unwrap();
        assert_eq!(v["result"], "pong");
        assert_eq!(v["id"], 1);
    }

    #[tokio::test]
    async fn a_notification_sends_no_response() {
        let msgs = run(r#"{"jsonrpc":"2.0","method":"ping"}"#).await;
        assert!(msgs.is_empty());
    }

    #[tokio::test]
    async fn a_search_notification_queues_the_query_without_a_reply() {
        let msgs = run(r#"{"jsonrpc":"2.0","method":"search","params":{"text":"x"}}"#).await;
        assert!(msgs.is_empty(), "the worker streams the payload later");
    }

    #[tokio::test]
    async fn an_empty_search_line_cancels_the_pending_search() {
        let (tx, mut rx) = mpsc::channel::<String>(32);
        let search = Search::spawn(tx.clone());
        let mut pending = JoinSet::new();
        handle(
            r#"{"jsonrpc":"2.0","method":"search","params":{"text":"x"}}"#,
            &tx,
            &search,
            &mut pending,
        )
        .await;
        handle(
            r#"{"jsonrpc":"2.0","method":"search","params":{"text":""}}"#,
            &tx,
            &search,
            &mut pending,
        )
        .await;

        // the cancel lands before the test yields, so the query's payload is
        // superseded: nothing may stream
        let outcome = tokio::time::timeout(Duration::from_millis(500), rx.recv()).await;
        assert!(outcome.is_err(), "the cancelled payload must not stream");
    }

    #[tokio::test]
    async fn a_partial_payload_streams_before_the_final_one() {
        let (tx, mut out) = mpsc::channel::<String>(8);
        let (request, rx) = watch::channel(None);
        let dispatch = |_query: String, emit: Option<Emit>| async move {
            if let Some(emit) = emit {
                let rows: Vec<ResultItem> =
                    serde_json::from_value(json!([{ "title": "first" }])).unwrap();
                let _ = emit.try_send(rows);
            }
            vec![serde_json::from_value(json!({ "title": "final" })).unwrap()]
        };
        tokio::spawn(run_worker(rx, tx, dispatch));
        request.send_replace(Some(SearchQuery {
            text: "x".to_string(),
            search_id: Some(17),
        }));

        let first = tokio::time::timeout(Duration::from_secs(1), out.recv())
            .await
            .unwrap()
            .unwrap();
        let second = tokio::time::timeout(Duration::from_secs(1), out.recv())
            .await
            .unwrap()
            .unwrap();
        let first: Value = serde_json::from_str(&first).unwrap();
        let second: Value = serde_json::from_str(&second).unwrap();
        assert_eq!(first["method"], "results_partial");
        assert_eq!(first["params"]["search_id"], 17);
        assert_eq!(first["params"]["items"][0]["title"], "first");
        assert_eq!(second["method"], "results");
        assert_eq!(second["params"]["search_id"], 17);
        assert_eq!(second["params"]["items"][0]["title"], "final");
    }

    #[tokio::test]
    async fn a_superseded_search_aborts_its_dispatch() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        let finished = Arc::new(AtomicBool::new(false));
        let (tx, mut out) = mpsc::channel::<String>(8);
        let (request, rx) = watch::channel(None);
        let dispatch = {
            let finished = Arc::clone(&finished);
            move |query: String, _emit| {
                let finished = Arc::clone(&finished);
                async move {
                    if query == "slow" {
                        tokio::time::sleep(Duration::from_secs(5)).await;
                        finished.store(true, Ordering::SeqCst);
                    }
                    Vec::new()
                }
            }
        };
        tokio::spawn(run_worker(rx, tx, dispatch));

        request.send_replace(Some(SearchQuery {
            text: "slow".to_string(),
            search_id: None,
        }));
        tokio::time::sleep(Duration::from_millis(20)).await;
        request.send_replace(Some(SearchQuery {
            text: "fast".to_string(),
            search_id: None,
        }));

        let line = tokio::time::timeout(Duration::from_secs(1), out.recv())
            .await
            .expect("the newer search answers")
            .expect("the worker is alive");
        let reply: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(reply["method"], "results");
        assert_eq!(reply["params"], json!([]));
        // the slow dispatch is dropped, so its future never reaches its end
        assert!(!finished.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn a_failed_dispatch_finishes_the_identified_search() {
        let (tx, mut out) = mpsc::channel::<String>(8);
        let (request, rx) = watch::channel(None);
        let dispatch = |query: String, _emit: Option<Emit>| async move {
            assert_ne!(query, "fail");
            Vec::new()
        };
        tokio::spawn(run_worker(rx, tx, dispatch));
        request.send_replace(Some(SearchQuery {
            text: "fail".to_string(),
            search_id: Some(17),
        }));

        let line = tokio::time::timeout(Duration::from_secs(1), out.recv())
            .await
            .unwrap()
            .unwrap();
        let reply: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(reply["method"], "results");
        assert_eq!(reply["params"], json!({ "search_id": 17, "items": [] }));
    }

    #[tokio::test]
    async fn a_non_json_line_returns_32700() {
        let msgs = run("firefox").await;
        assert_eq!(msgs.len(), 1);
        let v: Value = serde_json::from_str(&msgs[0]).unwrap();
        assert_eq!(v["error"]["code"], -32700);
        assert_eq!(v["id"], Value::Null);
    }

    #[tokio::test]
    async fn a_missing_method_returns_32600() {
        let msgs = run(r#"{"jsonrpc":"2.0","params":null,"id":8}"#).await;
        let v: Value = serde_json::from_str(&msgs[0]).unwrap();
        assert_eq!(v["error"]["code"], -32600);
    }

    #[tokio::test]
    async fn a_non_20_object_returns_32600() {
        let msgs = run(r#"{"method":"ping","id":1}"#).await;
        let v: Value = serde_json::from_str(&msgs[0]).unwrap();
        assert_eq!(v["error"]["code"], -32600);
    }

    #[tokio::test]
    async fn unknown_method_returns_32601() {
        let msgs = run(r#"{"jsonrpc":"2.0","method":"nope","id":7}"#).await;
        let v: Value = serde_json::from_str(&msgs[0]).unwrap();
        assert_eq!(v["error"]["code"], -32601);
    }

    #[test]
    fn command_takes_the_action_directly_and_preserves_nested_plugin_data() {
        let action = Action::Plugin {
            plugin: "notes".into(),
            action: "save".into(),
            payload: Some(json!({"lines": ["a\nb", "c"], "flags": {"pinned": true}})),
        };
        let params = serde_json::to_value(&action).unwrap();
        assert_eq!(command_payload(Some(&params)).unwrap(), action);
        assert!(command_payload(Some(&json!({ "on_click": params }))).is_err());
    }

    #[tokio::test]
    async fn a_command_with_a_bad_payload_returns_32602() {
        let msgs =
            run(r#"{"jsonrpc":"2.0","method":"command","params":{"type":"nope"},"id":3}"#).await;
        let v: Value = serde_json::from_str(&msgs[0]).unwrap();
        assert_eq!(v["error"]["code"], -32602);
    }

    #[tokio::test]
    async fn a_detached_launch_returns_null() {
        let msgs = run(
            r#"{"jsonrpc":"2.0","method":"command","params":{"type":"run","cmd":"true"},"id":4}"#,
        )
        .await;
        let v: Value = serde_json::from_str(&msgs[0]).unwrap();
        assert_eq!(v, json!({"jsonrpc": "2.0", "id": 4, "result": null}));
    }

    #[tokio::test]
    async fn a_missing_plugin_returns_a_command_error() {
        let msgs = run(
            r#"{"jsonrpc":"2.0","method":"command","params":{"type":"plugin","plugin":"nope","action":"x"},"id":5}"#,
        )
        .await;
        let v: Value = serde_json::from_str(&msgs[0]).unwrap();
        assert_eq!(v["id"], 5);
        assert_eq!(v["error"]["code"], -32000);
        assert!(v.get("result").is_none());
    }

    #[tokio::test]
    async fn a_failed_builtin_replies_only_to_requests() {
        let mut request = json!({"jsonrpc":"2.0","method":"command",
            "params":{"type":"terminal","uri":"https://example.org"}});
        assert!(run(&request.to_string()).await.is_empty());
        request["id"] = json!("terminal");
        let msgs = run(&request.to_string()).await;
        assert_eq!(msgs.len(), 1);
        let reply: Value = serde_json::from_str(&msgs[0]).unwrap();
        assert_eq!(reply["id"], "terminal");
        assert_eq!(reply["error"]["code"], -32000);
    }

    #[test]
    fn default_params_round_trip_set_and_clear() {
        let scope = "file-search";
        for action_id in [Some("terminal"), None] {
            let params = serde_json::to_value(DefaultParams { scope, action_id }).unwrap();
            assert_eq!(params, json!({"scope": scope, "action_id": action_id}));
            let decoded = default_params(Some(&params)).unwrap();
            assert_eq!(decoded.scope, scope);
            assert_eq!(decoded.action_id, action_id);
        }

        let legacy = json!({"scope": scope, "extra": true});
        assert_eq!(default_params(Some(&legacy)).unwrap().action_id, None);
    }

    #[test]
    fn default_params_require_an_object_with_a_string_scope() {
        for params in [json!(["scope", "action"]), json!({}), json!({"scope": 1})] {
            assert!(default_params(Some(&params)).is_err(), "{params}");
        }
    }

    #[tokio::test]
    async fn default_requires_a_scope() {
        // no scope means no DB write, so this cannot touch real history
        let msgs = run(r#"{"jsonrpc":"2.0","method":"default","id":12}"#).await;
        let v: Value = serde_json::from_str(&msgs[0]).unwrap();
        assert_eq!(v["error"]["code"], -32602);
    }

    #[tokio::test]
    async fn default_rejects_a_non_string_action_id() {
        let msgs = run(
            r#"{"jsonrpc":"2.0","method":"default","params":{"scope":"x","action_id":42},"id":13}"#,
        )
        .await;
        let v: Value = serde_json::from_str(&msgs[0]).unwrap();
        assert_eq!(v["error"]["code"], -32602);
    }

    #[tokio::test]
    async fn invalid_params_returns_32602() {
        let msgs = run(r#"{"jsonrpc":"2.0","method":"search","params":42,"id":9}"#).await;
        let v: Value = serde_json::from_str(&msgs[0]).unwrap();
        assert_eq!(v["error"]["code"], -32602);
    }

    #[tokio::test]
    async fn search_with_empty_text_returns_32602() {
        // an absent/empty query is not a search
        let msgs = run(r#"{"jsonrpc":"2.0","method":"search","id":10}"#).await;
        let v: Value = serde_json::from_str(&msgs[0]).unwrap();
        assert_eq!(v["error"]["code"], -32602);
    }

    #[test]
    fn search_accepts_text_and_an_optional_search_id() {
        let p: Value = serde_json::from_str(r#"{"text":"firefox"}"#).unwrap();
        let query = search_query(Some(&p)).unwrap().unwrap();
        assert_eq!(query.text, "firefox");
        assert_eq!(query.search_id, None);

        let p = json!({"text": "firefox", "search_id": 17});
        assert_eq!(search_query(Some(&p)).unwrap().unwrap().search_id, Some(17));
    }

    #[test]
    fn absent_or_null_search_params_mean_no_query() {
        assert!(search_query(None).unwrap().is_none());
        assert!(search_query(Some(&Value::Null)).unwrap().is_none());
    }

    #[test]
    fn search_rejects_invalid_params() {
        // text must be an object field; bare strings and a `query` alias are rejected
        for p in [
            json!("firefox"),
            json!({}),
            json!({"query": "x"}),
            json!({"text": 42}),
            json!(["x", 17]),
            json!({"text": "x", "search_id": -1}),
        ] {
            assert!(search_query(Some(&p)).is_err(), "{p}");
        }
    }

    #[test]
    fn record_param_reads_a_nested_command() {
        let command = Action::Run { cmd: "ls".into() };
        let mut params = serde_json::to_value(RecordParams { on_click: &command }).unwrap();
        assert_eq!(params, json!({"on_click": {"type": "run", "cmd": "ls"}}));
        assert_eq!(record_param(Some(&params)).unwrap(), command);
        params["extra"] = json!(true);
        assert_eq!(record_param(Some(&params)).unwrap(), command);
    }

    #[test]
    fn record_requires_an_object_with_a_valid_on_click() {
        assert!(record_param(None).is_err());
        for params in [
            Value::Null,
            json!({"type": "run", "cmd": "ls"}),
            json!([{"type": "run", "cmd": "ls"}]),
            json!({"on_click": null}),
            json!({"on_click": {"type": "run"}}),
        ] {
            assert!(record_param(Some(&params)).is_err(), "{params}");
        }
    }
}
