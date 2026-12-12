use std::collections::VecDeque;
use std::sync::mpsc::Sender;

use super::IconKey;

pub(super) const MAX_PENDING: usize = 32;

struct Active {
    id: u64,
    key: IconKey,
    valid: bool,
}

pub(super) struct DecodeQueue {
    jobs: Sender<(u64, IconKey)>,
    next_id: u64,
    active: Option<Active>,
    visible: VecDeque<IconKey>,
    warm: VecDeque<IconKey>,
    peak: usize,
}

impl DecodeQueue {
    pub fn new(jobs: Sender<(u64, IconKey)>) -> Self {
        Self {
            jobs,
            next_id: 0,
            active: None,
            visible: VecDeque::new(),
            warm: VecDeque::new(),
            peak: 0,
        }
    }

    pub fn peak(&self) -> usize {
        self.peak
    }

    pub fn clear(&mut self) {
        self.invalidate(|_| true);
        self.peak = 0;
    }

    pub fn invalidate(&mut self, remove: impl Fn(&IconKey) -> bool) {
        self.visible.retain(|key| !remove(key));
        self.warm.retain(|key| !remove(key));
        if let Some(active) = &mut self.active
            && remove(&active.key)
        {
            active.valid = false;
        }
    }

    pub fn discard_queued(&mut self) {
        self.visible.clear();
        self.warm.clear();
    }

    /// Each draw reasserts its visible misses, dropping previews scrolled away.
    pub fn begin_frame(&mut self) {
        self.visible.clear();
    }

    fn len(&self) -> usize {
        self.visible.len() + self.warm.len() + usize::from(self.active.is_some())
    }

    pub fn request(&mut self, key: IconKey, visible: bool) {
        if self
            .active
            .as_ref()
            .is_some_and(|job| job.valid && job.key == key)
            || self.visible.contains(&key)
        {
            return;
        }
        if visible {
            self.warm.retain(|queued| queued != &key);
            if self.len() >= MAX_PENDING && self.warm.pop_back().is_none() {
                self.visible.pop_front();
            }
            self.visible.push_back(key);
        } else {
            if self.len() >= MAX_PENDING || self.warm.contains(&key) {
                return;
            }
            self.warm.push_back(key);
        }
        self.peak = self.peak.max(self.len());
        self.dispatch();
    }

    /// One outstanding decode also bounds the completed pixmaps awaiting delivery.
    fn dispatch(&mut self) {
        if self.active.is_some() {
            return;
        }
        let Some(key) = self.visible.pop_front().or_else(|| self.warm.pop_front()) else {
            return;
        };
        let id = self.next_id;
        self.next_id = id.wrapping_add(1);
        if self.jobs.send((id, key.clone())).is_ok() {
            self.active = Some(Active {
                id,
                key,
                valid: true,
            });
        } else {
            self.clear();
        }
    }

    pub fn complete(&mut self, id: u64, key: &IconKey) -> bool {
        let Some(active) = &self.active else {
            return false;
        };
        if active.id != id || &active.key != key {
            return false;
        }
        let valid = active.valid;
        self.active = None;
        self.dispatch();
        valid
    }
}
