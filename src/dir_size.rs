//! Recursive directory size engine.
//!
//! Computes the total on-disk size of a directory subtree in the background
//! using `jwalk` for traversal. Results are memoised in a process-wide
//! cache keyed by `(canonical_path, mtime)` so re-visits are instant and each
//! subtree is walked at most once.
//!
//! # Caching
//!
//! The cache key includes the directory's own `mtime`. If the directory's
//! mtime changes (i.e. children were added/removed), the cached total is
//! considered stale.
//!
//! Note: a file's *content* can change without touching its parent directory's
//! mtime, so our cache will not reflect that kind of change until the entry
//! is manually refreshed. For this tool (disk cleanup) that is acceptable:
//! files always carry their size directly from `direntry.metadata()`, and
//! stale directory totals are only off by however much a handful of files
//! grew or shrunk since last scan.
//!
//! # Cancellation
//!
//! The engine itself does not cancel running walks. Instead, each result is
//! emitted to an `on_progress` callback; the caller is expected to compare a
//! generation counter and drop stale results. The walk runs to completion so
//! the cache is populated either way.
//!
//! # Parallelism
//!
//! Independent roots run in parallel. Each worker reads its own subtree so a
//! walk never blocks waiting for another worker from the same pool.

use jwalk::rayon::{ThreadPool, ThreadPoolBuilder};
use jwalk::{Parallelism, WalkDirGeneric};
use rustc_hash::{FxHashMap, FxHashSet};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::SystemTime;

use crate::fs_scan::{SizeState, on_disk_bytes};

/// Returns `true` if `meta` is a hardlinked file already counted in this walk.
///
/// On Unix we dedupe by `(dev, ino)` so each inode is summed once, matching
/// `du`'s default. Std metadata does not expose link counts or inode ids on
/// other platforms, so the dedup is a no-op there.
#[cfg(unix)]
fn already_counted_hardlink(
    meta: &std::fs::Metadata,
    seen_inodes: &mut FxHashSet<(u64, u64)>,
) -> bool {
    use std::os::unix::fs::MetadataExt;
    meta.nlink() > 1 && !seen_inodes.insert((meta.dev(), meta.ino()))
}

#[cfg(not(unix))]
fn already_counted_hardlink(
    _meta: &std::fs::Metadata,
    _seen_inodes: &mut FxHashSet<(u64, u64)>,
) -> bool {
    false
}

/// Cached per-directory aggregate: total on-disk bytes plus the most recent
/// mtime seen anywhere in the subtree (the dir's own mtime reflects only
/// direct child add/remove, which is misleading for "last modified"). The
/// dir's own mtime at walk time is stored too as the validity stamp: a
/// lookup compares it against the live mtime and treats a mismatch as a
/// miss.
///
/// `recursive_mtime` does double duty as the stale flag: explicit
/// invalidation and the cache-write-time propagation set it to `None`
/// rather than removing the entry. `lookup_cached` then treats `None` as
/// a miss (forcing a re-walk), but the entry stays in the map so the
/// next walk can compare its new size against the prior one and
/// propagate the invalidation further up the chain.
#[derive(Copy, Clone, Debug)]
struct CachedAgg {
    own_mtime: SystemTime,
    size: u64,
    recursive_mtime: Option<SystemTime>,
}

#[derive(Default)]
struct Cache {
    entries: FxHashMap<PathBuf, CachedAgg>,
    invalidated: FxHashMap<PathBuf, u64>,
    revision: u64,
}

static CACHE: LazyLock<Mutex<Cache>> = LazyLock::new(Mutex::default);

/// Callback invoked for every directory whose size is settled during a walk.
/// Receives the directory path, either the computed size or `Unknown`, and —
/// when known — the maximum mtime across the subtree (so dir rows can show
/// "last modified anywhere inside", not just "last direct-child change").
type ProgressFn<'a> = dyn Fn(&Path, SizeState, Option<SystemTime>) + 'a;
type Completion = Box<dyn FnOnce(SizeState, Option<SystemTime>) + Send>;

struct Requests {
    stamp: (u64, Option<SystemTime>),
    callbacks: Vec<Completion>,
}

struct RootWalk {
    current: Requests,
    next: Option<Requests>,
}

/// Parallel size computer with a shared cache.
pub struct SizeEngine {
    pool: ThreadPool,
    walks: Mutex<FxHashMap<PathBuf, RootWalk>>,
}

impl SizeEngine {
    pub fn new() -> Self {
        let threads = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4);
        let pool = ThreadPoolBuilder::new()
            .num_threads(threads)
            .thread_name(|i| format!("space-size-{}", i))
            .build()
            .expect("build rayon pool");
        Self {
            pool,
            walks: Mutex::default(),
        }
    }

    /// Share a walk between consumers of the same root. If the root changes
    /// or a refresh invalidates it, run one fresh pass after the active one.
    pub fn compute_root(
        self: &Arc<Self>,
        dir: PathBuf,
        done: impl FnOnce(SizeState, Option<SystemTime>) + Send + 'static,
    ) {
        let path = match std::fs::canonicalize(dir) {
            Ok(path) => path,
            Err(error) => return done(SizeState::Unknown(error.kind()), None),
        };
        let mtime = std::fs::metadata(&path)
            .ok()
            .and_then(|m| m.modified().ok());
        let mut walks = self.walks.lock().unwrap();
        let cache = CACHE.lock().unwrap();
        let stamp = (
            cache.invalidated.get(&path).copied().unwrap_or_default(),
            mtime,
        );
        let cached = cache
            .entries
            .get(&path)
            .copied()
            .filter(|agg| agg.recursive_mtime.is_some() && Some(agg.own_mtime) == mtime);
        drop(cache);
        if let Some(walk) = walks.get_mut(&path) {
            let requests = if walk.current.stamp == stamp && walk.next.is_none() {
                &mut walk.current
            } else {
                walk.next.get_or_insert_with(|| Requests {
                    stamp,
                    callbacks: Vec::new(),
                })
            };
            requests.stamp = stamp;
            requests.callbacks.push(Box::new(done));
            return;
        }
        if let Some(agg) = cached {
            drop(walks);
            done(SizeState::Known(agg.size), agg.recursive_mtime);
            return;
        }
        walks.insert(
            path.clone(),
            RootWalk {
                current: Requests {
                    stamp,
                    callbacks: vec![Box::new(done)],
                },
                next: None,
            },
        );
        drop(walks);
        let engine = self.clone();
        self.pool.spawn(move || {
            loop {
                let result = std::cell::Cell::new((SizeState::Unknown(ErrorKind::Other), None));
                walk_and_aggregate(&path, &|reported, state, time| {
                    if reported == path {
                        result.set((state, time));
                    }
                });
                let mut walks = engine.walks.lock().unwrap();
                let walk = walks.get_mut(&path).unwrap();
                let next = walk.next.take();
                let again = next.is_some();
                let finished = match next {
                    Some(next) => std::mem::replace(&mut walk.current, next),
                    None => walks.remove(&path).unwrap().current,
                };
                drop(walks);
                let (state, time) = result.get();
                for callback in finished.callbacks {
                    callback(state, time);
                }
                if !again {
                    break;
                }
            }
        });
    }

    /// Schedule the size of `dir` (and all its descendant directories) to be
    /// computed in the background. For each directory settled by the walk,
    /// including every subdirectory visited, not only `dir`, `on_progress`
    /// is invoked with the resolved `SizeState`. The root is reported using
    /// the caller's path, including relative paths and symlink components.
    ///
    /// Cache hits short-circuit: if `dir`'s `(path, mtime)` is already cached,
    /// `on_progress` is invoked synchronously on the calling thread with
    /// `SizeState::Known(size)` and no thread is spawned. The `generation`
    /// argument is accepted only for caller convenience (it is not inspected
    /// by the engine); callers capture it in `on_progress` to discard stale
    /// results.
    #[cfg(test)]
    pub fn compute(
        &self,
        dir: PathBuf,
        _generation: u64,
        on_progress: Box<dyn Fn(&Path, SizeState, Option<SystemTime>) + Send>,
    ) {
        // Fast path: cache hit for the top-level dir. This is the common case
        // when re-navigating into a previously-walked tree.
        if let Some((_, agg)) = lookup_cached(&dir) {
            on_progress(&dir, SizeState::Known(agg.size), agg.recursive_mtime);
            return;
        }

        self.pool
            .spawn(move || walk_and_aggregate(&dir, &*on_progress));
    }
}

/// Look up a dir's cached aggregate. Returns `(canonical_path, agg)` on a
/// fresh hit, or `None` if there is no entry, the entry has been marked
/// stale (`recursive_mtime == None`), or the dir's mtime has moved since
/// the entry was written.
fn lookup_cached(dir: &Path) -> Option<(PathBuf, CachedAgg)> {
    let canon = std::fs::canonicalize(dir).ok()?;
    let current_mtime = std::fs::metadata(&canon).ok()?.modified().ok()?;
    let cache = CACHE.lock().ok()?;
    let agg = cache.entries.get(&canon).copied()?;
    let fresh = agg.recursive_mtime.is_some() && agg.own_mtime == current_mtime;
    fresh.then_some((canon, agg))
}

/// Synchronous cache probe for callers that need just the size. Returns
/// `None` on a cache miss or any I/O error reading the directory's
/// mtime. Does not schedule a walk; use [`SizeEngine::compute`] if a
/// miss should trigger background work.
pub fn lookup_cached_size(dir: &Path) -> Option<u64> {
    lookup_cached(dir).map(|(_, agg)| agg.size)
}

/// Synchronous cache probe returning `(size, recursive_mtime)`. Mirrors
/// the payload that [`SizeEngine::compute`] would deliver via
/// `on_progress` on a cache hit, minus the event-loop hop — callers that
/// own the target row synchronously can use this to avoid a first-frame
/// flash of "pending" state for already-walked directories.
pub fn lookup_cached_total(dir: &Path) -> Option<(u64, Option<SystemTime>)> {
    lookup_cached(dir).map(|(_, agg)| (agg.size, agg.recursive_mtime))
}

/// Return the last-known cached total for `dir`, even if the entry has
/// been marked stale (`recursive_mtime == None`) or its `own_mtime` no
/// longer matches. Callers use this as a display placeholder while the
/// async walk settles the fresh value, so an invalidated ancestor still
/// shows something meaningful instead of a "pending" flash.
pub fn lookup_last_known_total(dir: &Path) -> Option<(u64, Option<SystemTime>)> {
    let canon = std::fs::canonicalize(dir).ok()?;
    let cache = CACHE.lock().ok()?;
    let agg = cache.entries.get(&canon).copied()?;
    Some((agg.size, agg.recursive_mtime))
}

/// Mark cache entries for every path in `paths` and for all of their
/// ancestor directories as stale. Call after a filesystem mutation under
/// those paths so ancestors stop serving their pre-mutation total. A
/// directory's own mtime changes only when its direct children do; when
/// contents change deeper in the subtree the mtime up the chain stays
/// the same and the cache would still hit, so we need this explicit
/// signal. Setting `recursive_mtime = None` flips lookup to miss while
/// preserving the prior `size`, so a subsequent walk can compare its
/// new value against the old one and the cache-write-time check can
/// propagate the staleness further up.
pub fn invalidate_ancestors_of_paths<I, P>(paths: I)
where
    I: IntoIterator<Item = P>,
    P: AsRef<Path>,
{
    let mut targets: FxHashSet<PathBuf> = FxHashSet::default();
    for p in paths {
        let mut cur: Option<PathBuf> = Some(p.as_ref().to_path_buf());
        while let Some(x) = cur {
            if let Ok(c) = std::fs::canonicalize(&x) {
                targets.insert(c);
            }
            targets.insert(x.clone());
            cur = x.parent().map(|q| q.to_path_buf());
        }
    }
    if let Ok(mut cache) = CACHE.lock() {
        cache.revision += 1;
        let revision = cache.revision;
        for path in targets {
            if let Some(entry) = cache.entries.get_mut(&path) {
                entry.recursive_mtime = None;
            }
            cache.invalidated.insert(path, revision);
        }
    }
}

struct OpenDirectory {
    path: PathBuf,
    own_mtime: SystemTime,
    newest: SystemTime,
    bytes: u64,
    read_error: Option<ErrorKind>,
}

/// jwalk yields entries in depth-first order. When the walk leaves a
/// directory, settle it and roll its totals into the still-open parent.
fn finish_directory(
    stack: &mut Vec<OpenDirectory>,
    root: &Path,
    revision: u64,
    on_progress: &ProgressFn<'_>,
) {
    let dir = stack.pop().unwrap();
    let reported = if let Some(parent) = stack.last_mut() {
        parent.bytes = parent.bytes.saturating_add(dir.bytes);
        parent.newest = parent.newest.max(dir.newest);
        dir.path.as_path()
    } else {
        root
    };
    if let Some(kind) = dir.read_error {
        on_progress(reported, SizeState::Unknown(kind), None);
        return;
    }
    let agg = CachedAgg {
        own_mtime: dir.own_mtime,
        size: dir.bytes,
        recursive_mtime: Some(dir.newest),
    };
    {
        let mut cache = CACHE.lock().unwrap();
        if cache
            .invalidated
            .get(&dir.path)
            .is_none_or(|&r| r <= revision)
            && cache
                .entries
                .insert(dir.path.clone(), agg)
                .is_some_and(|p| p.size != dir.bytes)
        {
            // Walker paths are already canonical cache keys.
            for parent in dir.path.ancestors().skip(1) {
                if let Some(entry) = cache.entries.get_mut(parent) {
                    entry.recursive_mtime = None;
                }
            }
        }
    }
    on_progress(reported, SizeState::Known(dir.bytes), Some(dir.newest));
}

fn walk_and_aggregate(root: &Path, on_progress: &ProgressFn<'_>) {
    let revision = CACHE.lock().unwrap().revision;
    let canon_root = match std::fs::canonicalize(root) {
        Ok(path) => path,
        Err(error) => return on_progress(root, SizeState::Unknown(error.kind()), None),
    };
    let walker = WalkDirGeneric::<((), ())>::new(canon_root)
        .follow_links(false)
        .skip_hidden(false)
        .parallelism(Parallelism::Serial);
    let mut stack: Vec<OpenDirectory> = Vec::new();
    let mut seen_inodes = FxHashSet::default();
    for result in walker {
        let entry = match result {
            Ok(entry) => entry,
            Err(error) => {
                if error.depth() == 0 {
                    return on_progress(root, SizeState::Unknown(walk_error_kind(&error)), None);
                }
                log::trace!("size: walk error: {error}");
                continue;
            }
        };
        while stack.len() > entry.depth() {
            finish_directory(&mut stack, root, revision, on_progress);
        }
        if entry.file_type.is_dir() {
            let mtime = entry
                .metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            stack.push(OpenDirectory {
                path: entry.path(),
                own_mtime: mtime,
                newest: mtime,
                bytes: 0,
                read_error: entry
                    .read_children
                    .as_ref()
                    .and_then(|rc| rc.error())
                    .map(walk_error_kind),
            });
        } else if entry.file_type.is_file()
            && let Some(parent) = stack.last_mut()
            && let Ok(meta) = entry.metadata()
            && !already_counted_hardlink(&meta, &mut seen_inodes)
        {
            parent.bytes = parent.bytes.saturating_add(on_disk_bytes(&meta));
            if let Ok(mtime) = meta.modified() {
                parent.newest = parent.newest.max(mtime);
            }
        }
    }
    if stack.is_empty() {
        on_progress(root, SizeState::Unknown(ErrorKind::Other), None);
    }
    while !stack.is_empty() {
        finish_directory(&mut stack, root, revision, on_progress);
    }
}

fn walk_error_kind(error: &jwalk::Error) -> ErrorKind {
    error
        .io_error()
        .map_or(ErrorKind::Other, std::io::Error::kind)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    #[test]
    fn missing_root_reports_not_found() {
        let parent = tempfile::tempdir().unwrap();
        let engine = Arc::new(SizeEngine::new());
        let (send, receive) = std::sync::mpsc::channel();
        engine.compute_root(parent.path().join("gone"), move |state, _| {
            send.send(state).unwrap();
        });
        assert_eq!(
            receive
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap(),
            SizeState::Unknown(ErrorKind::NotFound)
        );
    }

    #[test]
    fn simultaneous_requests_share_a_pass_and_refresh_gets_a_new_one() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().canonicalize().unwrap();
        let file = path.join("data");
        std::fs::write(&file, []).unwrap();
        let engine = Arc::new(SizeEngine {
            pool: ThreadPoolBuilder::new().num_threads(1).build().unwrap(),
            walks: Mutex::default(),
        });
        let (release, blocker) = std::sync::mpsc::channel();
        let (ready, started) = std::sync::mpsc::channel();
        engine.pool.spawn(move || {
            ready.send(()).unwrap();
            blocker.recv().unwrap();
        });
        started
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        let (send, receive) = std::sync::mpsc::channel();
        let first = send.clone();
        engine.compute_root(path.clone(), move |state, _| {
            std::fs::write(file, [1; 8192]).unwrap();
            first.send(state).unwrap();
        });
        let second = send.clone();
        engine.compute_root(path.clone(), move |state, _| second.send(state).unwrap());
        invalidate_ancestors_of_paths([&path]);
        engine.compute_root(path.clone(), move |state, _| send.send(state).unwrap());
        release.send(()).unwrap();
        let next = || {
            receive
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap()
        };
        assert_eq!(next(), SizeState::Known(0));
        assert_eq!(next(), SizeState::Known(0));
        let fresh = next();
        let bytes = on_disk_bytes(&std::fs::metadata(path.join("data")).unwrap());
        assert_eq!(fresh, SizeState::Known(bytes));
        assert_eq!(lookup_cached_size(&path), Some(bytes));
    }

    /// Build a small on-disk tree we control end-to-end, so cache warm/cold
    /// behaviour is observable without depending on `$HOME`.
    ///
    /// Layout:
    ///   root/
    ///     a.bin (1000 bytes)
    ///     sub/
    ///       b.bin (2000 bytes)
    ///       inner/
    ///         c.bin (4000 bytes)
    ///
    /// The expected total is summed from the files' actual on-disk block
    /// counts after creation: the engine reports `blocks*512`, which depends
    /// on cluster size and filesystem compression, so a hard-coded logical
    /// total would flake across filesystems.
    fn make_fixture() -> (PathBuf, u64) {
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let pid = std::process::id();
        let root = std::env::temp_dir().join(format!("space-dir-size-{}-{}", pid, nanos));
        std::fs::create_dir_all(root.join("sub/inner")).unwrap();
        let files = [
            ("a.bin", 1000usize),
            ("sub/b.bin", 2000),
            ("sub/inner/c.bin", 4000),
        ];
        let mut expected: u64 = 0;
        for (rel, len) in files {
            let p = root.join(rel);
            std::fs::write(&p, vec![0u8; len]).unwrap();
            expected = expected.saturating_add(on_disk_bytes(&std::fs::metadata(&p).unwrap()));
        }
        (root, expected)
    }

    #[test]
    fn one_worker_completes_cold_and_cached_relative_roots() {
        let temp = tempfile::tempdir_in(".").unwrap();
        let root = temp.path().file_name().unwrap().to_owned();
        let engine = SizeEngine {
            pool: ThreadPoolBuilder::new().num_threads(1).build().unwrap(),
            walks: Mutex::default(),
        };
        for generation in 0..2 {
            let (send, receive) = std::sync::mpsc::channel();
            engine.compute(
                PathBuf::from(&root),
                generation,
                Box::new(move |path, state, _| send.send((path.to_owned(), state)).unwrap()),
            );
            assert_eq!(
                receive
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .unwrap(),
                (PathBuf::from(&root), SizeState::Known(0))
            );
        }
    }

    /// Cold run walks the tree, warm run must hit the cache and still report
    /// `SizeState::Known(size)` for the root. Guards the specific regression
    /// tracked in the prior WIP: warm observed `Unknown` or nothing.
    #[test]
    fn cold_then_warm_hits_cache_with_known_size() {
        let (root, expected) = make_fixture();
        let engine = SizeEngine::new();

        let cold = run_once(&engine, &root, 1);
        assert_eq!(
            cold.root_total,
            Some(expected),
            "cold walk should report the full {} bytes",
            expected
        );

        let warm = run_once(&engine, &root, 2);
        assert_eq!(
            warm.root_total,
            Some(expected),
            "warm walk must still emit SizeState::Known({})",
            expected
        );

        // Cold touched many dirs; warm on a cache hit should emit exactly
        // one progress event (for the root only).
        assert_eq!(
            warm.dirs_seen, 1,
            "warm should short-circuit to a single cache-hit emission"
        );
        // And it should be virtually instantaneous. Give generous slack to
        // keep the check robust on slow CI / loaded machines.
        assert!(
            warm.elapsed < std::time::Duration::from_millis(50),
            "warm completed in {:?}, expected <50ms cache hit",
            warm.elapsed
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Regression guard for the UI-responsiveness fix: the walker emits a
    /// callback for every directory in the subtree, but the controller wraps
    /// that callback in a visibility-scope filter so only direct children of
    /// the currently-viewed dir ever make it through. This test builds a
    /// multi-level tree, runs the walker with a filter matching only the
    /// top-level children, and asserts that the filter fired for those
    /// direct children and nothing deeper.
    ///
    /// Layout (identical to `make_fixture`):
    ///   root/
    ///     a.bin (file, never filtered in: not a dir)
    ///     sub/            <- direct child, filtered in
    ///       b.bin
    ///       inner/        <- grandchild, MUST be filtered out
    ///         c.bin
    #[test]
    fn scope_filter_only_fires_for_direct_children() {
        let (root, _) = make_fixture();
        let canon_root = std::fs::canonicalize(&root).unwrap();
        let engine = SizeEngine::new();

        // Build the "visible" set: direct-child dirs of `root`. The walker
        // will settle and emit for every directory, including the root
        // itself, `sub`, and `sub/inner`. Only `sub` is a direct child, so
        // only that path should pass the filter.
        let mut visible: FxHashMap<PathBuf, ()> = FxHashMap::default();
        for e in std::fs::read_dir(&canon_root).unwrap() {
            let e = e.unwrap();
            if e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                visible.insert(e.path(), ());
                if let Ok(c) = std::fs::canonicalize(e.path()) {
                    visible.insert(c, ());
                }
            }
        }

        // Counters: how many raw callbacks did the walker emit, and how
        // many survived the scope filter.
        let raw = Arc::new(AtomicU64::new(0));
        let filtered_hits: Arc<Mutex<Vec<PathBuf>>> = Arc::new(Mutex::new(Vec::new()));
        let root_done = Arc::new(Mutex::new(false));
        let cv = Arc::new(std::sync::Condvar::new());

        let raw_cb = raw.clone();
        let filtered_cb = filtered_hits.clone();
        let root_done_cb = root_done.clone();
        let cv_cb = cv.clone();
        let target = root.clone();
        let visible_for_cb = visible.clone();

        engine.compute(
            root.clone(),
            1,
            Box::new(move |p, _s, _m| {
                raw_cb.fetch_add(1, Ordering::Relaxed);
                if visible_for_cb.contains_key(p) {
                    filtered_cb.lock().unwrap().push(p.to_path_buf());
                }
                // Use the root completion to synchronize the test.
                if p == target {
                    *root_done_cb.lock().unwrap() = true;
                    cv_cb.notify_all();
                }
            }),
        );
        let mut g = root_done.lock().unwrap();
        while !*g {
            g = cv.wait(g).unwrap();
        }

        // Walker should see every directory in the tree: root, sub, and
        // sub/inner (at minimum).
        assert!(
            raw.load(Ordering::Relaxed) >= 3,
            "walker should emit for every dir; saw {}",
            raw.load(Ordering::Relaxed)
        );

        // But the scope filter should only admit direct children of `root`,
        // i.e. `sub`. Neither `root` itself nor `sub/inner` are direct
        // children of the currently-viewed dir in this setup.
        let hits = filtered_hits.lock().unwrap();
        assert_eq!(
            hits.len(),
            1,
            "scope filter should admit exactly one direct child, got {:?}",
            *hits
        );
        let sub_path = canon_root.join("sub");
        let sub_alt = root.join("sub");
        assert!(
            hits.iter().any(|h| h == &sub_path || h == &sub_alt),
            "the one admitted hit should be `sub`; got {:?}",
            *hits
        );

        // And crucially: the grandchild `sub/inner` must never have been
        // admitted, even though the walker settled it.
        let inner_path = canon_root.join("sub").join("inner");
        let inner_alt = root.join("sub").join("inner");
        assert!(
            !hits.iter().any(|h| h == &inner_path || h == &inner_alt),
            "scope filter leaked a grandchild into the admitted set: {:?}",
            *hits
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Hardlinked files must be counted once per walk, matching `du`'s default.
    /// Container overlay storage hardlinks shared files across layer dirs; without
    /// this, reported sizes balloon (the motivating case: a 480 MiB podman layer
    /// that reported 2.65 GiB).
    #[cfg(unix)]
    #[test]
    fn hardlinks_counted_once_per_walk() {
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let root = std::env::temp_dir().join(format!(
            "space-dir-size-hardlink-{}-{}",
            std::process::id(),
            nanos
        ));
        std::fs::create_dir_all(root.join("layer_a")).unwrap();
        std::fs::create_dir_all(root.join("layer_b")).unwrap();
        let original = root.join("layer_a/big.bin");
        std::fs::write(&original, vec![0u8; 10_000]).unwrap();
        std::fs::hard_link(&original, root.join("layer_b/big.bin")).unwrap();

        let expected = on_disk_bytes(&std::fs::metadata(&original).unwrap());
        let engine = SizeEngine::new();
        let run = run_once(&engine, &root, 1);
        assert_eq!(
            run.root_total,
            Some(expected),
            "hardlinked inode must be counted once, not once per link"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Directories should report the max mtime across their subtree, not
    /// their own `st_mtime` (which only reflects direct child add/remove).
    /// This guards the case the user hit: `root/` unchanged since long ago,
    /// but `root/sub/file.txt` written recently — the row should show the
    /// recent time, not the stale dir time.
    #[test]
    fn recursive_mtime_reflects_deepest_change() {
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let root = std::env::temp_dir().join(format!(
            "space-dir-size-rmtime-{}-{}",
            std::process::id(),
            nanos
        ));
        std::fs::create_dir_all(root.join("sub")).unwrap();
        // Record root's own mtime *before* touching anything deeper. On
        // Linux, creating a grandchild file bumps `sub`'s mtime but not
        // `root`'s, which is the whole point — root's stat mtime stays
        // older than the new file's.
        let root_own_mtime = std::fs::metadata(&root).unwrap().modified().unwrap();
        // Let wall clock advance enough that filesystem-granularity mtimes
        // can distinguish the two events. ext4/btrfs are nanosecond, but
        // tmpfs on older kernels falls back to seconds — pause a touch
        // more than one second to be safe.
        std::thread::sleep(std::time::Duration::from_millis(1100));
        let deep = root.join("sub/file.txt");
        std::fs::write(&deep, b"hi").unwrap();
        let deep_mtime = std::fs::metadata(&deep).unwrap().modified().unwrap();
        assert!(
            deep_mtime > root_own_mtime,
            "test setup: deep file must be newer than root"
        );

        let engine = SizeEngine::new();
        let run = run_once(&engine, &root, 1);
        let reported = run
            .root_recursive_mtime
            .expect("recursive mtime should be delivered");
        assert!(
            reported >= deep_mtime,
            "recursive mtime {:?} should cover deep file {:?}",
            reported,
            deep_mtime
        );
        assert!(
            reported > root_own_mtime,
            "recursive mtime {:?} should exceed root's own mtime {:?}",
            reported,
            root_own_mtime
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Pause so a directory mtime bump becomes distinguishable from the
    /// value stored during the walk even on filesystems with coarse
    /// (one-second) timestamp granularity. Same convention as
    /// `recursive_mtime_reflects_deepest_change`.
    fn wait_for_mtime_granularity() {
        std::thread::sleep(std::time::Duration::from_millis(1100));
    }

    /// A direct-child add bumps the dir's own mtime, which is the validity
    /// stamp stored inside each cache entry. The next lookup must miss
    /// (forcing a re-walk), the last-known probe must still serve the prior
    /// total as a display placeholder, and the re-walk must land the grown
    /// total.
    #[test]
    fn mtime_bump_misses_lookup_and_rewalk_updates() {
        let (root, expected) = make_fixture();
        let engine = SizeEngine::new();
        assert_eq!(run_once(&engine, &root, 1).root_total, Some(expected));

        wait_for_mtime_granularity();
        let new_file = root.join("d.bin");
        std::fs::write(&new_file, vec![0u8; 3000]).unwrap();
        let new_bytes = on_disk_bytes(&std::fs::metadata(&new_file).unwrap());

        assert!(
            lookup_cached_total(&root).is_none(),
            "moved own_mtime must invalidate the cache entry"
        );
        assert_eq!(
            lookup_last_known_total(&root).map(|(s, _)| s),
            Some(expected),
            "placeholder must still serve the pre-change total"
        );

        let run = run_once(&engine, &root, 2);
        assert_eq!(run.root_total, Some(expected + new_bytes));
        assert!(
            run.dirs_seen > 1,
            "an mtime-invalidated dir must re-walk, not short-circuit"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// `invalidate_ancestors_of_paths` is also called with `self.current`
    /// from the F5/"Refresh" paths, which rely on the *passed path itself*
    /// being staled, not only its ancestors.
    #[test]
    fn invalidate_marks_the_passed_path_itself_stale() {
        let (root, expected) = make_fixture();
        let engine = SizeEngine::new();
        assert_eq!(run_once(&engine, &root, 1).root_total, Some(expected));
        assert!(lookup_cached_total(&root).is_some());

        invalidate_ancestors_of_paths([&root]);
        assert!(
            lookup_cached_total(&root).is_none(),
            "F5 on the current dir must force a re-walk of that dir"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Deleting a file deep in a walked tree bumps only its immediate
    /// parent's mtime; untouched ancestors keep fresh-looking entries and
    /// would serve the pre-delete total forever. After the mutation paths
    /// call `invalidate_ancestors_of_paths` with the deleted path, the
    /// whole ancestor chain must be stale (fresh probe misses, last-known
    /// probe preserves the old total), and the next visit's re-walk must
    /// settle the corrected size and restore freshness.
    #[test]
    fn invalidate_of_deleted_descendant_stales_chain_and_rewalk_fixes() {
        let (root, expected) = make_fixture();
        let engine = SizeEngine::new();
        assert_eq!(run_once(&engine, &root, 1).root_total, Some(expected));

        let victim = root.join("sub/inner/c.bin");
        let victim_bytes = on_disk_bytes(&std::fs::metadata(&victim).unwrap());
        std::fs::remove_file(&victim).unwrap();

        // Precondition, and the reason explicit invalidation exists at all:
        // root's own mtime never moved (only `inner`'s did), so without the
        // invalidation step the cache happily serves the stale total.
        assert_eq!(
            lookup_cached_total(&root).map(|(s, _)| s),
            Some(expected),
            "untouched ancestor mtime means the cache would still hit"
        );

        // The deleted path no longer exists on disk, so canonicalize fails
        // for it, but every ancestor it had must be marked stale.
        invalidate_ancestors_of_paths([&victim]);
        for dir in [root.join("sub/inner"), root.join("sub"), root.clone()] {
            assert!(
                lookup_cached_total(&dir).is_none(),
                "{} must be stale after invalidate",
                dir.display()
            );
        }
        assert_eq!(
            lookup_last_known_total(&root).map(|(s, _)| s),
            Some(expected),
            "stale entry must keep its last-known size as placeholder"
        );

        let run = run_once(&engine, &root, 2);
        assert_eq!(run.root_total, Some(expected - victim_bytes));
        for dir in [root.join("sub/inner"), root.join("sub"), root.clone()] {
            assert!(
                lookup_cached_total(&dir).is_some(),
                "{} must be fresh again after the re-walk",
                dir.display()
            );
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    /// The propagation path: when a background walk discovers that a dir's
    /// size differs from its prior cached value, every ancestor of that dir
    /// must be marked stale so their totals re-walk on the next visit. This
    /// is what lets "walk the trash files dir after trash::delete" propagate
    /// up to ~/.local/share without computing the parents by hand.
    #[test]
    fn walk_size_change_marks_ancestors_stale() {
        let (root, expected) = make_fixture();
        let engine = SizeEngine::new();
        assert_eq!(run_once(&engine, &root, 1).root_total, Some(expected));

        // An external mutation shrinks `inner`; nobody called invalidate,
        // so `sub` and `root` still look fresh to the cache.
        let victim = root.join("sub/inner/c.bin");
        let victim_bytes = on_disk_bytes(&std::fs::metadata(&victim).unwrap());
        wait_for_mtime_granularity();
        std::fs::remove_file(&victim).unwrap();
        let inner = root.join("sub/inner");

        // Walking the changed dir (analogue of the trash-dir walk) must
        // stale its ancestors: their totals embed the pre-delete size.
        assert_eq!(run_once(&engine, &inner, 2).root_total, Some(0));
        assert!(lookup_cached_total(&inner).is_some());
        for dir in [root.join("sub"), root.clone()] {
            assert!(
                lookup_cached_total(&dir).is_none(),
                "{} must be staled by the walk's size-change check",
                dir.display()
            );
        }
        assert_eq!(
            lookup_last_known_total(&root).map(|(s, _)| s),
            Some(expected),
            "propagated staleness must keep the old total as placeholder"
        );

        let run = run_once(&engine, &root, 3);
        assert_eq!(run.root_total, Some(expected - victim_bytes));
        assert!(lookup_cached_total(&root).is_some());

        let _ = std::fs::remove_dir_all(&root);
    }

    /// The mirror of the propagation test: a stale-flagged dir that re-walks
    /// to the *same* size must not mark its ancestors. Their cached totals
    /// embedded the old value and that value is still right; re-staling
    /// them would force pointless re-walks all the way up the chain.
    ///
    /// `invalidate_ancestors_of_paths` always stales the full chain, so the
    /// "dir stale, ancestors fresh" state can't be produced through the
    /// public API; flip the flag on the cache entry directly.
    #[test]
    fn unchanged_rewalk_does_not_stale_ancestors() {
        let (root, expected) = make_fixture();
        let engine = SizeEngine::new();
        assert_eq!(run_once(&engine, &root, 1).root_total, Some(expected));

        let inner = std::fs::canonicalize(root.join("sub/inner")).unwrap();
        let inner_size = on_disk_bytes(&std::fs::metadata(root.join("sub/inner/c.bin")).unwrap());
        {
            let mut cache = CACHE.lock().unwrap();
            cache.entries.get_mut(&inner).unwrap().recursive_mtime = None;
        }
        assert!(lookup_cached_total(&inner).is_none());

        let run = run_once(&engine, &inner, 2);
        assert_eq!(run.root_total, Some(inner_size));

        // The re-walked dir is fresh again...
        assert!(lookup_cached_total(&inner).is_some());
        // ...and nothing upstream got staled by a no-change comparison.
        assert!(
            lookup_cached_total(&root.join("sub")).is_some(),
            "unchanged size must not propagate staleness to sub"
        );
        assert!(
            lookup_cached_total(&root).is_some(),
            "unchanged size must not propagate staleness to root"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Growing a file's *contents* changes no directory mtime, so the cache
    /// keeps serving the old total: a documented blind spot of the mtime
    /// validity stamp. The explicit-invalidation escape hatch (F5, or a
    /// mutation call site) must still route around it.
    #[test]
    fn content_change_served_stale_until_invalidate() {
        let (root, expected) = make_fixture();
        let engine = SizeEngine::new();
        assert_eq!(run_once(&engine, &root, 1).root_total, Some(expected));

        let victim = root.join("sub/inner/c.bin");
        let old_bytes = on_disk_bytes(&std::fs::metadata(&victim).unwrap());
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&victim)
            .unwrap();
        f.write_all(&vec![0u8; 9000]).unwrap();
        drop(f);
        let new_bytes = on_disk_bytes(&std::fs::metadata(&victim).unwrap());
        assert!(new_bytes > old_bytes, "test setup: file must have grown");

        // The blind spot: no dir mtime in the chain moved, so the stale
        // total still hits.
        assert_eq!(
            lookup_cached_total(&root).map(|(s, _)| s),
            Some(expected),
            "content-only change is invisible to the mtime check"
        );

        invalidate_ancestors_of_paths([&victim]);
        assert!(lookup_cached_total(&root).is_none());
        assert_eq!(
            run_once(&engine, &root, 2).root_total,
            Some(expected + (new_bytes - old_bytes))
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Neither probe must fabricate a size for a dir that was never walked:
    /// the row stays in Calculating until the walk lands rather than
    /// showing a bogus value. Invalidating a path with no cache entries
    /// must be a no-op rather than a panic.
    #[test]
    fn probes_return_none_for_never_cached_dir() {
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let root = std::env::temp_dir().join(format!(
            "space-dir-size-probe-{}-{}",
            std::process::id(),
            nanos
        ));
        std::fs::create_dir_all(&root).unwrap();

        assert!(lookup_cached_size(&root).is_none());
        assert!(lookup_cached_total(&root).is_none());
        assert!(lookup_last_known_total(&root).is_none());
        invalidate_ancestors_of_paths([root.join("never-existed.bin"), root.clone()]);

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Ad-hoc probe against a real path:
    /// `SPACE_PROBE=/some/dir cargo test --release -- --nocapture --ignored size_probe`
    #[test]
    #[ignore]
    fn size_probe() {
        let Ok(path) = std::env::var("SPACE_PROBE") else {
            eprintln!("set SPACE_PROBE=<dir> to run this probe");
            return;
        };
        let engine = SizeEngine::new();
        let run = run_once(&engine, Path::new(&path), 1);
        eprintln!(
            "PROBE {}: total={} bytes, dirs_seen={}, elapsed={:?}",
            path,
            run.root_total
                .map(|n| n.to_string())
                .unwrap_or_else(|| "UNKNOWN".into()),
            run.dirs_seen,
            run.elapsed,
        );
    }

    /// `cargo test --release -- --nocapture --ignored bench_home_cold_then_warm`
    /// to measure wall-clock time of the engine against `$HOME`.
    #[test]
    #[ignore]
    fn bench_home_cold_then_warm() {
        let home = dirs::home_dir().expect("HOME");
        let engine = SizeEngine::new();

        let cold = run_once(&engine, &home, 1);
        eprintln!(
            "COLD: {:?}, total={}, dirs_seen={}",
            cold.elapsed,
            cold.root_total
                .map(|n| format!("{} bytes", n))
                .unwrap_or_else(|| "UNKNOWN".into()),
            cold.dirs_seen,
        );

        let warm = run_once(&engine, &home, 2);
        eprintln!(
            "WARM: {:?}, total={}, dirs_seen={}",
            warm.elapsed,
            warm.root_total
                .map(|n| format!("{} bytes", n))
                .unwrap_or_else(|| "UNKNOWN".into()),
            warm.dirs_seen,
        );
    }

    struct BenchRun {
        elapsed: std::time::Duration,
        root_total: Option<u64>,
        root_recursive_mtime: Option<SystemTime>,
        dirs_seen: u64,
    }

    fn run_once(engine: &SizeEngine, dir: &Path, generation: u64) -> BenchRun {
        let hits = Arc::new(AtomicU64::new(0));
        let total = Arc::new(std::sync::Mutex::new(None::<u64>));
        let rec_mtime: Arc<std::sync::Mutex<Option<SystemTime>>> =
            Arc::new(std::sync::Mutex::new(None));
        let done = Arc::new(std::sync::Mutex::new(false));
        let cv = Arc::new(std::sync::Condvar::new());

        let hits_cb = hits.clone();
        let total_cb = total.clone();
        let rec_mtime_cb = rec_mtime.clone();
        let done_cb = done.clone();
        let cv_cb = cv.clone();
        let target = dir.to_owned();

        let start = std::time::Instant::now();
        engine.compute(
            dir.to_path_buf(),
            generation,
            Box::new(move |p, s, m| {
                hits_cb.fetch_add(1, Ordering::Relaxed);
                if p == target {
                    if let SizeState::Known(n) = s {
                        *total_cb.lock().unwrap() = Some(n);
                    }
                    *rec_mtime_cb.lock().unwrap() = m;
                    let mut g = done_cb.lock().unwrap();
                    *g = true;
                    cv_cb.notify_all();
                }
            }),
        );
        // Wait for the root's own result to come in. If the compute hit the
        // cache, this fired synchronously before `compute` returned.
        let mut g = done.lock().unwrap();
        while !*g {
            g = cv.wait(g).unwrap();
        }
        BenchRun {
            elapsed: start.elapsed(),
            root_total: *total.lock().unwrap(),
            root_recursive_mtime: *rec_mtime.lock().unwrap(),
            dirs_seen: hits.load(Ordering::Relaxed),
        }
    }
}
