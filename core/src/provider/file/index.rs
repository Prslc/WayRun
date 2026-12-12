mod builder;
mod format;
mod scan;
#[cfg(test)]
mod test_support;
mod update;

use std::fs;
use std::io;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant, UNIX_EPOCH};

use memmap2::Mmap;
use tokio::sync::{Notify, oneshot};

use self::builder::build;
use self::format::{Index, exclude_hash, layout_ok, u32_at};
use self::scan::search_in;
use self::update::{changed_dirs, patch, worth_patching};
use crate::config::Files;
use crate::system::fs::{StagedWrite, create_dir_private, trim_allocator};
use crate::wire::ResultItem;

/// Records kept; beyond it the build stops and reports that on stderr.
pub(super) const MAX_ENTRIES: usize = 1_000_000;
/// How long a mapped index may sit unused before it is unmapped; above
/// [`REFRESH_TTL`] so an idle reopen answers from the map, not the walk.
const IDLE: Duration = Duration::from_secs(120);
/// How long before a query re-checks the walk's freshness in the background.
const REFRESH_TTL: Duration = Duration::from_secs(60);
/// The only providers the index serves.
const OWNERS: [&str; 2] = ["file-search", "path-search"];

struct State {
    /// The mapped image and when a query last touched it. One field, so a map
    /// can never be held without its idle clock.
    live: Option<(Arc<Mmap>, Instant)>,
    last_check: Option<Instant>,
    files: Option<Files>,
    has_owner: bool,
    generation: u64,
    clean: bool,
}

impl State {
    const fn new() -> Self {
        Self {
            live: None,
            last_check: None,
            files: None,
            has_owner: false,
            generation: 0,
            clean: false,
        }
    }

    fn enabled(&self) -> bool {
        self.has_owner && self.files.as_ref().is_some_and(|files| files.index)
    }

    fn invalidate(&mut self) {
        self.generation += 1;
        self.live = None;
        self.last_check = None;
    }

    fn set_files(&mut self, files: &Files, path: Option<&Path>) {
        if self.files.as_ref() != Some(files) {
            self.files = Some(files.clone());
            self.invalidate();
        }
        self.remove_disabled_cache(path);
    }

    fn set_owner(&mut self, has_owner: bool, path: Option<&Path>) {
        if self.has_owner != has_owner {
            self.has_owner = has_owner;
            self.invalidate();
        }
        self.remove_disabled_cache(path);
    }

    fn remove_disabled_cache(&mut self, path: Option<&Path>) {
        if self.enabled() || self.clean {
            return;
        }
        if let Some(path) = path {
            self.clean = match fs::remove_file(path) {
                Ok(()) => true,
                Err(error) => error.kind() == io::ErrorKind::NotFound,
            };
        }
    }

    fn current(&self, generation: u64) -> bool {
        self.generation == generation && self.enabled()
    }

    fn publish(
        &mut self,
        generation: u64,
        map: Arc<Mmap>,
        commit: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<bool> {
        if !self.current(generation) {
            return Ok(false);
        }
        commit()?;
        self.clean = false;
        self.live = Some((map, Instant::now()));
        Ok(true)
    }
}

static STATE: Mutex<State> = Mutex::new(State::new());
static BUILDING: AtomicBool = AtomicBool::new(false);
static REAPER: OnceLock<()> = OnceLock::new();
/// Wakes the reaper when an index is stored; it parks on this while nothing is
/// mapped, so an unmapped index costs no wakeups.
static WAKE: Notify = Notify::const_new();

fn lock() -> MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Answer a query from the mapped index, or `None` when there is none so the
/// caller falls back to the depth-3 walk.
pub fn search(
    home: &Path,
    query_lower: &str,
    want_dir: bool,
    name_only: bool,
    cancelled: &AtomicBool,
) -> Option<Vec<ResultItem>> {
    let map = {
        let mut state = lock();
        let (map, used) = state.live.as_mut()?;
        *used = Instant::now();
        Arc::clone(map)
    };
    let index = Index::parse(&map[..], home)?;
    Some(search_in(
        &index,
        query_lower,
        want_dir,
        name_only,
        cancelled,
    ))
}

/// Prepare the index for a query that needs to scan it.
pub async fn ensure(home: &Path) {
    let (recheck, mapped, job) = {
        let mut state = lock();
        if !state.enabled() {
            state.remove_disabled_cache(path().as_deref());
            return;
        }
        let now = Instant::now();
        let checked = state
            .last_check
            .is_some_and(|last| now.duration_since(last) < REFRESH_TTL);
        if checked && state.live.is_some() {
            return;
        }
        let Some(path) = path() else { return };
        let Some(guard) = BuildGuard::start() else {
            return;
        };
        // remember the attempt, not the success, so a failure waits a TTL too
        if !checked {
            state.last_check = Some(now);
        }
        let job = Job {
            generation: state.generation,
            path,
            exclude: state
                .files
                .as_ref()
                .expect("the index is enabled")
                .exclude
                .clone(),
            _guard: guard,
        };
        (!checked, state.live.is_some(), job)
    };
    if REAPER.set(()).is_ok() {
        tokio::spawn(reaper());
    }
    let home = home.to_path_buf();
    if !recheck {
        // no sweep is due, so this is a plain remap: bounded work this search
        // can wait for instead of answering from the walk
        let _ = tokio::task::spawn_blocking(move || remap(&home, job)).await;
    } else if mapped {
        // the mapped index answers this search while the sweep re-checks it
        tokio::task::spawn_blocking(move || refresh(&home, job, None));
    } else {
        let (ready, checked) = oneshot::channel();
        tokio::task::spawn_blocking(move || refresh(&home, job, Some(ready)));
        let _ = checked.await;
    }
}

pub fn owns(plugin_id: &str) -> bool {
    OWNERS.contains(&plugin_id)
}

/// Keep the cache only while the index has an owner; the registry calls this on
/// every rebuild, including the plugins.toml watcher's.
pub fn sync_enabled(has_owner: bool) {
    let config = crate::config::get();
    let mut state = lock();
    state.files.get_or_insert_with(|| config.files.clone());
    state.set_owner(has_owner, path().as_deref());
}

pub fn sync_files(files: &Files) {
    lock().set_files(files, path().as_deref());
}

/// Unmap an index nothing has used for [`IDLE`], so an idle launcher holds no
/// index pages; with nothing mapped the reaper parks until the next [`store`].
async fn reaper() {
    loop {
        let wait = {
            let state = lock();
            // with no map there is nothing to unmap: park until a store, not every IDLE
            state
                .live
                .as_ref()
                .map(|(_, used)| IDLE.saturating_sub(used.elapsed()))
        };
        let Some(wait) = wait else {
            WAKE.notified().await;
            continue;
        };
        tokio::select! {
            _ = tokio::time::sleep(wait.max(Duration::from_secs(1))) => {}
            // a store restarted the idle clock; compute the wait from it
            _ = WAKE.notified() => continue,
        }
        let mut state = lock();
        let Some((_, used)) = state.live.as_ref() else {
            continue;
        };
        if used.elapsed() >= IDLE {
            state.live = None;
            // `last_check` stands, or the next search would sweep again
            // drop the guard first so a search never queues behind the arena walk
            drop(state);
            trim_allocator();
        }
    }
}

struct Job {
    generation: u64,
    path: PathBuf,
    exclude: Vec<String>,
    _guard: BuildGuard,
}

struct BuildGuard;

impl BuildGuard {
    fn start() -> Option<Self> {
        if BUILDING.swap(true, Ordering::AcqRel) {
            return None;
        }
        Some(Self)
    }
}

impl Drop for BuildGuard {
    fn drop(&mut self) {
        BUILDING.store(false, Ordering::Release);
    }
}

/// The cached image for `home` plus the directories whose mtime moved with it;
/// `None` when it cannot serve queries. Only a due [`REFRESH_TTL`] check sweeps.
fn load_swept(
    path: &Path,
    home: &Path,
    exclude: &[String],
    sweep: bool,
) -> Option<(Arc<Mmap>, Vec<u32>)> {
    let map = load(path)?;
    let index = Index::parse(&map[..], home)?;
    if !layout_ok(&index) || index.exclude_hash != exclude_hash(exclude) {
        return None;
    }
    let moved = if sweep {
        changed_dirs(&index)
    } else {
        Vec::new()
    };
    Some((Arc::new(map), moved))
}

/// Hand a loaded image to the queries and report it the way a build reports
/// itself, so tools waiting on either line are not left hanging.
fn store_loaded(job: &Job, map: Arc<Mmap>) {
    let dirs = u32_at(&map[..], 8);
    let files = u32_at(&map[..], 12);
    let mb = map.len() / 1_000_000;
    if lock()
        .publish(job.generation, map, || Ok(()))
        .unwrap_or(false)
    {
        WAKE.notify_one();
        eprintln!("wayrun: file index {dirs} dirs, {files} files, {mb}MB (loaded)");
    }
}

/// Map the cache for a search whose sweep is not due: a cache that will not load
/// leaves the walk to answer this search and the next due sweep to repair it.
fn remap(home: &Path, job: Job) {
    if let Some((map, _)) = load_swept(&job.path, home, &job.exclude, false) {
        store_loaded(&job, map);
    }
}

/// A cold query waits for the sweep to publish a usable image before the rebuild.
fn refresh(home: &Path, job: Job, cold_query: Option<oneshot::Sender<()>>) {
    if !lock().current(job.generation) {
        return;
    }
    let exclude = &job.exclude;

    let loaded = load_swept(&job.path, home, exclude, true);
    if let Some((map, moved)) = &loaded {
        if moved.is_empty() || cold_query.is_some() {
            store_loaded(&job, Arc::clone(map));
        }
        if moved.is_empty() {
            return;
        }
    }
    // The query can now use the published mapping or fall back to the shallow walk.
    drop(cold_query);
    if !lock().current(job.generation) {
        return;
    }

    let patched = loaded.and_then(|(map, moved)| {
        let index = Index::parse(&map[..], home)?;
        worth_patching(&index, &moved)
            .then(|| patch(&index, &moved, exclude, MAX_ENTRIES))
            .flatten()
    });

    let started = Instant::now();
    let (tables, patched) = match patched {
        Some(tables) => (tables, true),
        None => {
            let Some(tables) = build(home, MAX_ENTRIES, exclude) else {
                eprintln!("wayrun: file index build skipped: the walk did not finish");
                return;
            };
            (tables, false)
        }
    };
    if !lock().current(job.generation) {
        return;
    }
    // the image streams to the file: materialising 30+ MB to hand to one
    // `write_all` would hold both copies at the peak
    let mut shape = (0u32, 0u32, 0usize);
    let write = write_index(&job, home, |file| {
        let mut buf = io::BufWriter::new(file);
        shape = tables.write_into(home, exclude, &mut buf)?;
        buf.flush()
    });
    match write {
        Ok(true) => WAKE.notify_one(),
        Ok(false) => return,
        Err(err) => {
            eprintln!("wayrun: file index write failed: {err}");
            return;
        }
    }

    let (dir_count, file_count, len) = shape;
    let capped = dir_count as usize + file_count as usize >= MAX_ENTRIES;
    let tag = if patched {
        " (patched)"
    } else if capped {
        " (capped)"
    } else {
        ""
    };
    eprintln!(
        "wayrun: file index {dir_count} dirs, {file_count} files, {}MB, {:.1}s{tag}",
        len / 1_000_000,
        started.elapsed().as_secs_f64(),
    );
    // the walk and the patch build their tables in the arena, and glibc keeps the
    // pages; hand them back now rather than at the reaper's idle unmap
    trim_allocator();
}

fn write_index(
    job: &Job,
    home: &Path,
    write: impl FnOnce(&mut fs::File) -> io::Result<()>,
) -> io::Result<bool> {
    if let Some(dir) = job.path.parent() {
        create_dir_private(dir)?;
    }
    let staged = StagedWrite::write(&job.path, write)?;
    let (map, _) = load_swept(staged.path(), home, &job.exclude, false)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid staged file index"))?;
    lock().publish(job.generation, map, || staged.commit())
}

/// `$HOME`, `$XDG_CACHE_HOME/wayrun/file-index.bin`.
fn path() -> Option<PathBuf> {
    Some(crate::system::fs::cache_root()?.join("file-index.bin"))
}

fn load(path: &Path) -> Option<Mmap> {
    let file = fs::File::open(path).ok()?;
    // SAFETY: the cache is only ever replaced by an atomic rename, never
    // written in place or truncated, so the mapping stays valid.
    unsafe { Mmap::map(&file).ok() }
}

pub(super) fn mtime_ns(path: &Path) -> Option<i64> {
    mtime_of(&fs::metadata(path).ok()?)
}

/// A stat's mtime, in nanoseconds since the epoch; negative before it.
fn mtime_of(meta: &fs::Metadata) -> Option<i64> {
    match meta.modified().ok()?.duration_since(UNIX_EPOCH) {
        Ok(since) => Some(since.as_nanos() as i64),
        Err(before) => Some(-(before.duration().as_nanos() as i64)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_index_owns_exactly_the_two_file_providers() {
        assert!(owns("file-search"));
        assert!(owns("path-search"));
        assert!(!owns("app-search"));
    }

    #[test]
    fn disabling_indexing_rejects_a_staged_write_and_a_pending_remap() {
        for disable_owner in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("file-index.bin");
            let files = Files::default();
            let mut state = State::new();
            state.set_files(&files, None);
            state.set_owner(true, Some(&path));
            let generation = state.generation;
            let stage =
                |bytes: &[u8]| StagedWrite::write(&path, |file| file.write_all(bytes)).unwrap();

            let initial = stage(b"initial");
            let map = Arc::new(load(initial.path()).unwrap());
            assert!(
                state
                    .publish(generation, Arc::clone(&map), || initial.commit())
                    .unwrap()
            );
            state.last_check = Some(Instant::now());
            let refresh = stage(b"outdated");
            let temporary = refresh.path().to_path_buf();
            let new_map = Arc::new(load(&temporary).unwrap());

            if disable_owner {
                state.set_owner(false, Some(&path));
            } else {
                state.set_files(
                    &Files {
                        index: false,
                        ..files.clone()
                    },
                    Some(&path),
                );
            }
            assert!(!path.exists());
            assert!(state.live.is_none());
            assert!(state.last_check.is_none());
            assert!(!state.publish(generation, map, || Ok(())).unwrap());

            state.set_files(&files, Some(&path));
            state.set_owner(true, Some(&path));
            assert!(
                !state
                    .publish(generation, new_map, || refresh.commit())
                    .unwrap()
            );
            assert!(!path.exists());
            assert!(!temporary.exists());
            assert!(state.live.is_none());

            let next = stage(b"current");
            let map = Arc::new(load(next.path()).unwrap());
            assert!(
                state
                    .publish(state.generation, map, || next.commit())
                    .unwrap()
            );
            assert_eq!(fs::read(&path).unwrap(), b"current");
        }
    }

    #[test]
    fn changing_exclusions_invalidates_a_refresh_even_if_the_previous_value_returns() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("file-index.bin");
        let files = Files::default();
        let mut state = State::new();
        state.set_files(&files, None);
        state.set_owner(true, Some(&path));
        let generation = state.generation;

        let staged = StagedWrite::write(&path, |file| file.write_all(b"outdated")).unwrap();
        let temporary = staged.path().to_path_buf();
        let map = Arc::new(load(&temporary).unwrap());
        state.set_files(
            &Files {
                exclude: vec!["new-exclusion".to_string()],
                ..files.clone()
            },
            Some(&path),
        );
        state.set_files(&files, Some(&path));

        assert!(!state.publish(generation, map, || staged.commit()).unwrap());
        assert!(!path.exists());
        assert!(!temporary.exists());
        assert!(state.live.is_none());
        assert!(state.last_check.is_none());
    }
}
