use std::collections::HashMap;

use tiny_skia::Pixmap;
use wayrun_core::wire::IconShape;

use super::render::intrinsic_size;

const MAX_BYTES: usize = 16 * 1024 * 1024;
const MAX_ENTRIES: usize = 512;
const MAX_MISSES: usize = 128;
const MAX_ASPECTS: usize = 128;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub(super) struct Variant {
    pub size: u32,
    pub shape: IconShape,
    pub tint: Option<[u8; 3]>,
}

struct Entry<T> {
    value: Option<T>,
    used: u64,
}

#[derive(Default)]
pub(super) struct Cache {
    // A hit borrows the path, including for every icon drawn during animation.
    entries: HashMap<String, HashMap<Variant, Entry<Pixmap>>>,
    aspects: HashMap<String, Entry<(u32, u32)>>,
    clock: u64,
    count: usize,
    bytes: usize,
    misses: usize,
}

impl Cache {
    pub fn lookup(&mut self, path: &str, variant: Variant) -> Option<&Option<Pixmap>> {
        let entry = self.entries.get_mut(path)?.get_mut(&variant)?;
        self.clock += 1;
        entry.used = self.clock;
        Some(&entry.value)
    }

    pub fn aspect(&mut self, path: &str) -> Option<(u32, u32)> {
        self.clock += 1;
        if let Some(entry) = self.aspects.get_mut(path) {
            entry.used = self.clock;
            return entry.value;
        }
        if self.aspects.len() == MAX_ASPECTS {
            let (oldest, _) = self
                .aspects
                .iter()
                .min_by_key(|(_, entry)| entry.used)
                .unwrap();
            self.aspects.remove(&oldest.clone());
        }
        let value = intrinsic_size(path).filter(|(width, height)| *width > 0 && *height > 0);
        self.aspects.insert(
            path.to_owned(),
            Entry {
                value,
                used: self.clock,
            },
        );
        value
    }

    pub fn insert(&mut self, path: String, variant: Variant, icon: Option<Pixmap>) {
        self.clock += 1;
        self.count += 1;
        self.bytes += icon.as_ref().map_or(0, |image| image.data().len());
        self.misses += usize::from(icon.is_none());
        let entry = Entry {
            value: icon,
            used: self.clock,
        };
        if let Some(old) = self.entries.entry(path).or_default().insert(variant, entry) {
            self.subtract(&old);
        }

        while self.bytes > MAX_BYTES || self.count > MAX_ENTRIES || self.misses > MAX_MISSES {
            let oldest = self
                .entries
                .iter()
                .flat_map(|(path, variants)| {
                    variants
                        .iter()
                        .map(move |(variant, entry)| (path, variant, entry))
                })
                .filter(|(_, _, entry)| {
                    if self.misses > MAX_MISSES {
                        entry.value.is_none()
                    } else {
                        self.bytes <= MAX_BYTES || entry.value.is_some()
                    }
                })
                .min_by_key(|(_, _, entry)| entry.used);
            let Some((path, variant, _)) = oldest else {
                break;
            };
            self.remove(&path.clone(), *variant);
        }
    }

    fn subtract(&mut self, entry: &Entry<Pixmap>) {
        self.count -= 1;
        match &entry.value {
            Some(icon) => self.bytes -= icon.data().len(),
            None => self.misses -= 1,
        }
    }

    fn remove(&mut self, path: &str, variant: Variant) {
        let Some(variants) = self.entries.get_mut(path) else {
            return;
        };
        let Some(old) = variants.remove(&variant) else {
            return;
        };
        if variants.is_empty() {
            self.entries.remove(path);
        }
        self.subtract(&old);
    }

    pub fn forget(&mut self, path: &str) {
        self.aspects.remove(path);
        if let Some(variants) = self.entries.remove(path) {
            for entry in variants.values() {
                self.subtract(entry);
            }
        }
    }

    pub fn drop_tinted(&mut self) {
        let tinted: Vec<_> = self
            .entries
            .iter()
            .flat_map(|(path, variants)| {
                variants
                    .keys()
                    .filter(|variant| variant.tint.is_some())
                    .map(move |variant| (path.clone(), *variant))
            })
            .collect();
        for (path, variant) in tinted {
            self.remove(&path, variant);
        }
    }

    pub fn stats(&self) -> (usize, usize, usize) {
        (self.bytes, self.misses, self.aspects.len())
    }
}
