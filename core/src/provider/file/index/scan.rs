use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};
use std::thread;

use crate::plugin::{Match, classify_bytes_confident, classify_ci_confident};
use crate::provider::file::entry_item;
use crate::provider::file::index::format::{Index, bloom64, bloom128, fold128, push_dir_path};
use crate::provider::file::path::{score_path, score_split_path};
use crate::provider::{SHOW_CAP, push_lowered};
use crate::wire::ResultItem;

/// Entries a scan must hold before it is split across threads; below it a
/// chunk's spawn costs more than the scan it would run.
pub(super) const PARALLEL_FLOOR: u32 = 8192;

/// The chunk count `n` entries split into: one per core, but never fewer than
/// [`PARALLEL_FLOOR`] entries per chunk, so a spawn buys more than it costs.
pub(super) fn threads_for(n: u32) -> u32 {
    thread::available_parallelism()
        .map_or(1, |num| num.get() as u32)
        .min(n.div_ceil(PARALLEL_FLOOR).max(1))
}

/// Run `chunk(start, end)` for each of `threads` disjoint ranges of `0..n`, and
/// collect the results in range order.
pub(super) fn par_chunks<T: Send>(
    n: u32,
    threads: u32,
    chunk: impl Fn(u32, u32) -> T + Sync,
) -> Vec<T> {
    if threads <= 1 {
        return vec![chunk(0, n)];
    }
    let len = n.div_ceil(threads);
    // rayon's scope rides the global parked pool the walk already links; the
    // indexed par-iter bridge would bring its own monomorphized plumbing.
    let slots: Vec<Mutex<Option<T>>> = (0..threads).map(|_| Mutex::new(None)).collect();
    let chunk = &chunk;
    rayon::scope(|scope| {
        for (at, slot) in slots.iter().enumerate() {
            scope.spawn(move |_| {
                let start = at as u32 * len;
                *slot.lock().unwrap_or_else(PoisonError::into_inner) =
                    Some(chunk(start, (start + len).min(n)));
            });
        }
    });
    slots
        .into_iter()
        .map(|slot| {
            slot.into_inner()
                .unwrap_or_else(PoisonError::into_inner)
                .expect("a chunk ran")
        })
        .collect()
}

/// The best [`SHOW_CAP`] candidates by score, ties keeping the earlier position,
/// with no row built until the scan is over.
#[derive(Default)]
pub(super) struct Top {
    heap: BinaryHeap<(Reverse<u32>, u32)>,
}

impl Top {
    pub(super) fn offer(&mut self, score: u32, position: u32) {
        if score == 0 {
            return;
        }
        if self.heap.len() == SHOW_CAP {
            // the worst kept row: the lowest score, and among equals the latest
            // position, which a new offer can only lose to
            if score <= self.heap.peek().expect("full").0.0 {
                return;
            }
            self.heap.pop();
        }
        self.heap.push((Reverse(score), position));
    }

    /// The kept `(score, position)` pairs in heap order; the merge orders them.
    fn into_candidates(self) -> Vec<(u32, u32)> {
        self.heap
            .into_vec()
            .into_iter()
            .map(|(Reverse(score), position)| (score, position))
            .collect()
    }
}

/// One chunk of a scan: `init` builds the thread's scratch, `scan` scores every
/// entry of `start..end` into the chunk's [`Top`].
fn scan_chunk<S>(
    start: u32,
    end: u32,
    cancelled: &AtomicBool,
    init: &impl Fn() -> S,
    scan: &impl Fn(&mut S, u32, &mut Top),
) -> Vec<(u32, u32)> {
    let mut scratch = init();
    let mut top = Top::default();
    const CANCEL_BATCH: u32 = 256;
    for start in (start..end).step_by(CANCEL_BATCH as usize) {
        if cancelled.load(Ordering::Relaxed) {
            return Vec::new();
        }
        for i in start..start.saturating_add(CANCEL_BATCH).min(end) {
            scan(&mut scratch, i, &mut top);
        }
    }
    top.into_candidates()
}

/// Merges per-chunk candidates into the best [`SHOW_CAP`] by (score, earlier
/// position), the order `rank_results` keeps among equal scores.
fn merge_chunks(chunks: impl IntoIterator<Item = Vec<(u32, u32)>>) -> Vec<(u32, u32)> {
    let mut all: Vec<(u32, u32)> = chunks.into_iter().flatten().collect();
    all.sort_by_key(|&(score, position)| (Reverse(score), position));
    all.truncate(SHOW_CAP);
    all
}

/// The best [`SHOW_CAP`] of `0..n` as scored by `scan`, in chunks on separate
/// threads; merging by (score, earlier position) keeps it thread-count-proof.
fn scan_top<S>(
    n: u32,
    cancelled: &AtomicBool,
    init: impl Fn() -> S + Sync,
    scan: impl Fn(&mut S, u32, &mut Top) + Sync,
) -> Vec<(u32, u32)> {
    let threads = threads_for(n);
    let chunks = par_chunks(n, threads, |start, end| {
        scan_chunk(start, end, cancelled, &init, &scan)
    });
    if cancelled.load(Ordering::Relaxed) {
        return Vec::new();
    }
    merge_chunks(chunks)
}

/// The bits a path-mode row's bloom must carry: every token's bigrams, OR'd in
/// both widths. A token with `/` joins across dir/name, which no row stores.
fn path_masks(query_lower: &str) -> (u64, u128) {
    let mut mask64 = 0;
    let mut mask128 = 0;
    for token in query_lower.split_whitespace() {
        if token.contains('/') {
            continue;
        }
        let bytes = token.as_bytes();
        mask64 |= bloom64(bytes);
        mask128 |= bloom128(bytes);
    }
    (mask64, mask128)
}

/// Answer one query on an already-built index. `name_only` matches the name
/// alone (`f` with a plain query); otherwise the whole path is matched.
pub(super) fn search_in(
    index: &Index,
    query_lower: &str,
    want_dir: bool,
    name_only: bool,
    cancelled: &AtomicBool,
) -> Vec<ResultItem> {
    let query_bytes = query_lower.as_bytes();
    let tier = |name: &[u8]| -> u32 {
        let kind = if name.is_ascii() {
            classify_bytes_confident(name, query_bytes)
        } else {
            classify_ci_confident(&String::from_utf8_lossy(name), query_lower)
        };
        kind.map_or(0, Match::weight)
    };

    // The bloom pre-filter: a row passes when its haystack can carry every bigram
    // the query (or each path token) has, which any real match can.
    let candidates = if want_dir && name_only {
        let name_mask = bloom64(query_bytes);
        scan_top(
            index.dir_count,
            cancelled,
            || (),
            |_, i, top| {
                // the stored path ends with the dir's own name, so its bloom
                // carries every bigram the name can carry
                if fold128(index.dir_bloom(i)) & name_mask != name_mask {
                    return;
                }
                let rec = index.dir(i);
                top.offer(tier(rec.name).saturating_sub(rec.depth), i);
            },
        )
    } else if want_dir {
        let (_, token_mask128) = path_masks(query_lower);
        let tokens: Vec<&str> = query_lower.split_whitespace().collect();
        scan_top(
            index.dir_count,
            cancelled,
            || (),
            |_, i, top| {
                if index.dir_bloom(i) & token_mask128 != token_mask128 {
                    return;
                }
                let rec = index.dir(i);
                let score = score_path(
                    &String::from_utf8_lossy(rec.name),
                    rec.path_lower,
                    query_lower,
                    &tokens,
                    rec.depth as usize,
                );
                top.offer(score, i);
            },
        )
    } else if name_only {
        let name_mask = bloom64(query_bytes);
        scan_top(
            index.file_count,
            cancelled,
            || (),
            |_, i, top| {
                if index.file_bloom(i) & name_mask != name_mask {
                    return;
                }
                let rec = index.file(i);
                // a zero score is dropped, so only a hit pays for the depth lookup
                let score = tier(rec.name);
                if score > 0 {
                    top.offer(score.saturating_sub(index.dir(rec.dir).depth + 1), i);
                }
            },
        )
    } else {
        let (token_mask64, _) = path_masks(query_lower);
        let tokens: Vec<&str> = query_lower.split_whitespace().collect();
        scan_top(
            index.file_count,
            cancelled,
            String::new,
            |name_lower, i, top| {
                let dir = index.file_dir(i);
                if token_mask64 != 0 {
                    let halves = index.file_bloom(i) | fold128(index.dir_bloom(dir));
                    if halves & token_mask64 != token_mask64 {
                        return;
                    }
                }
                let dir = index.dir(dir);
                let name = String::from_utf8_lossy(index.file(i).name);
                name_lower.clear();
                push_lowered(name_lower, &name);
                let score = score_split_path(
                    &name,
                    dir.path_lower,
                    name_lower,
                    query_lower,
                    &tokens,
                    dir.depth as usize + 1,
                );
                top.offer(score, i);
            },
        )
    };

    let mut path = PathBuf::new();
    let mut chain = Vec::new();
    let mut scored = Vec::with_capacity(candidates.len());
    for (score, slot) in candidates {
        if want_dir {
            push_dir_path(index, slot, &mut path, &mut chain);
        } else {
            let rec = index.file(slot);
            push_dir_path(index, rec.dir, &mut path, &mut chain);
            path.push(OsStr::from_bytes(rec.name));
        }
        scored.push((score, entry_item(&path, want_dir)));
    }
    crate::provider::rank_results(scored, false, SHOW_CAP)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::file::index::MAX_ENTRIES;
    use crate::provider::file::index::test_support::{
        build_ok, parsed, search_in, summaries, write,
    };
    use std::fs;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn an_index_round_trip_finds_a_path_any_depth() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let deep = home.join("a/b/c/d/e");
        write(&deep.join("deep.txt"));

        let bytes = build_ok(home, MAX_ENTRIES);
        let index = parsed(&bytes, home);

        let files = search_in(&index, "deep.txt", false, true);
        assert_eq!(files.len(), 1, "{:?}", summaries(&files));
        assert_eq!(files[0].title, "deep.txt");
        assert_eq!(
            files[0].summary.as_deref(),
            Some(deep.join("deep.txt").to_string_lossy().as_ref())
        );
        // `d` asks for directories only
        assert!(search_in(&index, "deep.txt", true, true).is_empty());
    }

    #[test]
    fn a_deeper_hit_ranks_below_a_shallower_one() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        write(&home.join("x.txt"));
        write(&home.join("a/b/x.txt"));

        let bytes = build_ok(home, MAX_ENTRIES);
        let index = parsed(&bytes, home);

        let files = search_in(&index, "x.txt", false, true);
        assert_eq!(files.len(), 2, "{:?}", summaries(&files));
        assert_eq!(
            files[0].summary.as_deref(),
            Some(home.join("x.txt").to_string_lossy().as_ref()),
            "the shallower hit leads"
        );
    }

    #[test]
    fn the_top_fifty_keep_the_highest_scores() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        for i in 0..30 {
            write(&home.join(format!("p{i}/hit.txt")));
            write(&home.join(format!("q{i}/sub/hit.txt")));
        }

        let bytes = build_ok(home, MAX_ENTRIES);
        let index = parsed(&bytes, home);

        let files = search_in(&index, "hit.txt", false, true);
        assert_eq!(files.len(), SHOW_CAP);
        let deep = summaries(&files)
            .iter()
            .filter(|path| path.contains("/sub/"))
            .count();
        assert_eq!(
            deep, 20,
            "all 30 shallow hits survive, 20 deep ones fill it"
        );
    }

    #[test]
    fn a_chunked_scan_keeps_the_serial_top() {
        // wide enough to be chunked wherever the test runs; ties and zero
        // scores are what the merge can get wrong
        let n = 3 * PARALLEL_FLOOR;
        let score = |i: u32| (i * 37) % 130;
        let mut serial = Top::default();
        for i in 0..n {
            serial.offer(score(i), i);
        }
        let mut expected = serial.into_candidates();
        expected.sort_by_key(|&(score, position)| (Reverse(score), position));

        let scanned = scan_top(
            n,
            &AtomicBool::new(false),
            || (),
            |_, i, top| top.offer(score(i), i),
        );
        assert_eq!(scanned, expected);
    }

    #[test]
    fn cancellation_stops_a_scan_before_the_next_batch() {
        let cancelled = AtomicBool::new(false);
        let visited = AtomicUsize::new(0);
        let scanned = scan_top(
            4096,
            &cancelled,
            || (),
            |_, i, top| {
                visited.fetch_add(1, Ordering::Relaxed);
                top.offer(1, i);
                cancelled.store(true, Ordering::Relaxed);
            },
        );
        assert!(scanned.is_empty());
        assert!(visited.load(Ordering::Relaxed) < 4096);
    }

    #[test]
    fn a_path_mode_query_matches_a_parent_directory() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        write(&home.join("sub/deep/x.txt"));

        let bytes = build_ok(home, MAX_ENTRIES);
        let index = parsed(&bytes, home);

        assert_eq!(search_in(&index, "sub/deep", false, false).len(), 1);
        assert_eq!(search_in(&index, "sub/deep", true, false).len(), 1);
        // the name alone does not carry it
        assert!(search_in(&index, "sub/deep", false, true).is_empty());
    }

    #[test]
    fn a_deeply_nested_hit_reports_its_full_path() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let mut deep = home.to_path_buf();
        for _ in 0..300 {
            deep.push("d");
        }
        write(&deep.join("deep.txt"));

        let bytes = build_ok(home, MAX_ENTRIES);
        let index = parsed(&bytes, home);

        let files = search_in(&index, "deep.txt", false, true);
        assert_eq!(files.len(), 1);
        assert_eq!(
            files[0].summary.as_deref(),
            Some(deep.join("deep.txt").to_string_lossy().as_ref())
        );
    }

    #[test]
    fn a_non_ascii_name_is_tiered_like_the_text_tier() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        // U+212A KELVIN SIGN lowercases to ASCII `k`, so this name is only
        // reachable through the text tier
        write(&home.join("\u{212A}elvin.txt"));

        let bytes = build_ok(home, MAX_ENTRIES);
        let index = parsed(&bytes, home);

        assert_eq!(search_in(&index, "k", false, true).len(), 1);
    }

    /// The bloom pre-filter only ever rejects rows no matcher could score: a
    /// non-ASCII haystack, a word-start hit, a spaced query and a path token.
    #[test]
    fn the_bloom_filter_keeps_every_kind_of_match() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        write(&home.join("\u{212A}elvin.txt"));
        write(&home.join("annual Report.pdf"));
        write(&home.join("My File.txt"));
        write(&home.join("single"));
        write(&home.join("proj/downloads/notes.txt"));

        let bytes = build_ok(home, MAX_ENTRIES);
        let index = parsed(&bytes, home);

        for query in [
            "kelvin",
            "k",
            "report",
            "annual report",
            "my file",
            "single",
        ] {
            assert_eq!(search_in(&index, query, false, true).len(), 1, "{query}");
        }
        assert_eq!(
            search_in(&index, "proj", true, false).len(),
            2,
            "a dir token reaches the dir and its child"
        );
        assert_eq!(
            search_in(&index, "downloads", false, false).len(),
            1,
            "a parent token"
        );
        assert_eq!(
            search_in(&index, "notes.txt", false, false).len(),
            1,
            "the name half"
        );
        // `downloads/notes` matches across the dir/name join, where no bloom
        // stores the boundary bigrams: the slashed token must filter nothing
        assert_eq!(search_in(&index, "downloads/notes", false, false).len(), 1);
    }

    #[test]
    fn a_non_utf8_home_still_indexes_and_searches() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join(OsStr::from_bytes(b"h\xffme"));
        let sub = OsStr::from_bytes(b"d\xffir");
        fs::create_dir(&home).unwrap();
        write(&home.join(sub).join("x.txt"));

        let bytes = build_ok(&home, MAX_ENTRIES);
        let index = parsed(&bytes, &home);

        let files = search_in(&index, "x.txt", false, true);
        assert_eq!(files.len(), 1);
        assert_eq!(
            files[0].summary.as_deref(),
            Some(home.join(sub).join("x.txt").to_string_lossy().as_ref()),
            "the reported path keeps the raw bytes"
        );
        // a path-mode `d` scan rebuilds each path from the stored home, so the
        // query's replacement char, not the temp dir's suffix, carries the match
        assert_eq!(search_in(&index, "\u{fffd}ir", true, false).len(), 1);
    }
}
