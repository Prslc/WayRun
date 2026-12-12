use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Instant;

pub(super) const CAPACITY: usize = 32;

pub(super) enum Message {
    Search {
        line: String,
        deadline: Instant,
    },
    Request {
        line: String,
        id: u64,
        deadline: Instant,
    },
    Cancel(String),
    Dismiss(String),
}

impl Message {
    pub(super) fn into_line(self, now: Instant) -> Option<String> {
        match self {
            Self::Cancel(line) | Self::Dismiss(line) => Some(line),
            Self::Search { line, deadline } | Self::Request { line, deadline, .. } => {
                (now < deadline).then_some(line)
            }
        }
    }
}

#[derive(Default)]
struct Queue {
    messages: VecDeque<Message>,
    closed: bool,
}

#[derive(Default)]
struct Shared {
    queue: Mutex<Queue>,
    ready: Condvar,
}

pub(super) struct Outbox(Arc<Shared>);
pub struct Requests(Arc<Shared>);

pub(super) fn channel() -> (Outbox, Requests) {
    let shared = Arc::new(Shared::default());
    (Outbox(shared.clone()), Requests(shared))
}

impl Outbox {
    pub(super) fn send(&self, message: Message) -> Result<(), &'static str> {
        let mut queue = self.0.queue.lock().unwrap();
        if queue.closed {
            return Err("the core writer stopped");
        }
        let messages = &mut queue.messages;
        if matches!(message, Message::Search { .. })
            && matches!(messages.back(), Some(Message::Search { .. }))
        {
            messages.pop_back();
        } else if messages.len() >= CAPACITY {
            // Reserve a control slot. With no intervening work, dismiss also
            // cancels the search and subsumes any repeated cancellation.
            match (&message, messages.back()) {
                (Message::Cancel(_) | Message::Dismiss(_), Some(Message::Dismiss(_))) => {
                    return Ok(());
                }
                (Message::Cancel(_) | Message::Dismiss(_), Some(Message::Cancel(_))) => {
                    messages.pop_back();
                }
                (Message::Cancel(_) | Message::Dismiss(_), _) => {}
                _ => return Err("the core queue is full"),
            }
        }
        messages.push_back(message);
        self.0.ready.notify_one();
        Ok(())
    }

    /// Once the writer owns the message its outcome must be treated as unknown.
    pub(super) fn cancel_request(&self, id: u64) -> bool {
        let mut queue = self.0.queue.lock().unwrap();
        let Some(index) = queue.messages.iter().position(
            |message| matches!(message, Message::Request { id: queued, .. } if *queued == id),
        ) else {
            return false;
        };
        queue.messages.remove(index);
        true
    }
}

impl Drop for Outbox {
    fn drop(&mut self) {
        self.0.queue.lock().unwrap().closed = true;
        self.0.ready.notify_one();
    }
}

impl Drop for Requests {
    fn drop(&mut self) {
        self.0.queue.lock().unwrap().closed = true;
    }
}

impl Requests {
    pub(super) fn recv(&self) -> Option<Message> {
        let queue = self.0.queue.lock().unwrap();
        let mut queue = self
            .0
            .ready
            .wait_while(queue, |queue| queue.messages.is_empty() && !queue.closed)
            .unwrap();
        queue.messages.pop_front()
    }

    #[cfg(test)]
    pub(super) fn try_iter(&self) -> impl Iterator<Item = Message> {
        std::iter::from_fn(|| self.0.queue.lock().unwrap().messages.pop_front())
    }
}
