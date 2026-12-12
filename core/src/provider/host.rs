use std::io;
use std::process::Stdio;
use std::time::Duration;

use serde_json::Value;
use tokio::process::{Child, Command};

pub(super) enum Frame {
    Reply(Value),
    Partial(Vec<Value>),
}

pub(super) fn reply_frame(mut message: Value, request_id: u64) -> Option<Frame> {
    let fields = message.as_object_mut()?;
    if fields.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return None;
    }
    if let Some(id) = fields.get("id") {
        if id.as_u64() != Some(request_id) || fields.contains_key("method") {
            return None;
        }
        return match (fields.get("result"), fields.get("error")) {
            (Some(_), None) => Some(Frame::Reply(message)),
            (None, Some(error))
                if error.get("code").and_then(Value::as_i64).is_some()
                    && error.get("message").and_then(Value::as_str).is_some() =>
            {
                Some(Frame::Reply(message))
            }
            _ => None,
        };
    }
    if fields.get("method").and_then(Value::as_str) != Some("partial")
        || fields.contains_key("result")
        || fields.contains_key("error")
    {
        return None;
    }
    let mut params = fields.remove("params")?;
    let params = params.as_object_mut()?;
    if params.get("id").and_then(Value::as_u64) != Some(request_id) {
        return None;
    }
    match params.remove("rows")? {
        Value::Array(rows) => Some(Frame::Partial(rows)),
        _ => None,
    }
}

pub(super) async fn spawn(command: &str) -> io::Result<Child> {
    let mut tries = 0;
    loop {
        let result = Command::new(command)
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn();
        match result {
            Err(error) if error.kind() == io::ErrorKind::ExecutableFileBusy && tries < 3 => {
                tries += 1;
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
            result => return result,
        }
    }
}
