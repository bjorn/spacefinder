//! Recursive directory size engine.
//!
//! Computes the total on-disk size of a directory subtree in the background
//! using a shared pool of directory readers. A process-wide cache retains
//! settled sizes and modification times for revisits.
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
//! A walk runs to completion even if the user navigates away. Callers
//! discard obsolete completions using their listing generation.
//!
//! # Parallelism
//!
//! Each job reads one directory. A parent subscribes to its children's
//! results and releases its worker while the children run.

use rayon::{ThreadPool, ThreadPoolBuilder};
use rustc_hash::{FxHashMap, FxHashSet};
use std::collections::hash_map::Entry;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::SystemTime;

use crate::fs_scan::{SizeState, on_disk_bytes};

/// Track multiply linked files while combining independent subtree totals.
#[derive(Clone, Default)]
struct Totals {
    bytes: u64,
    newest: Option<SystemTime>,
    links: FxHashMap<(u64, u64), u64>,
}

impl Totals {
    fn add_file(&mut self, meta: &fs::Metadata) {
        self.newest = self.newest.max(meta.modified().ok());
        let bytes = on_disk_bytes(meta);
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if meta.nlink() > 1 {
                match self.links.entry((meta.dev(), meta.ino())) {
                    Entry::Vacant(slot) => {
                        slot.insert(bytes);
                    }
                    Entry::Occupied(_) => return,
                }
            }
        }
        self.bytes = self.bytes.saturating_add(bytes);
    }

    fn merge(&mut self, mut child: Self) {
        self.newest = self.newest.max(child.newest);
        self.bytes = self.bytes.saturating_add(child.bytes);
        // Move the smaller inode set into the larger one.
        if self.links.len() < child.links.len() {
            std::mem::swap(&mut self.links, &mut child.links);
        }
        for (inode, bytes) in child.links {
            match self.links.entry(inode) {
                Entry::Vacant(slot) => {
                    slot.insert(bytes);
                }
                Entry::Occupied(_) => self.bytes = self.bytes.saturating_sub(bytes),
            }
        }
    }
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

impl CachedAgg {
    fn fresh_at(&self, mtime: Option<SystemTime>) -> bool {
        self.recursive_mtime.is_some() && Some(self.own_mtime) == mtime
    }
}

#[derive(Default)]
struct Cache {
    entries: FxHashMap<PathBuf, CachedAgg>,
    invalidated: FxHashMap<PathBuf, u64>,
    revision: u64,
}

static CACHE: LazyLock<Mutex<Cache>> = LazyLock::new(Mutex::default);

type ScanResult = Result<Arc<Totals>, ErrorKind>;
type Completion = Box<dyn FnOnce(ScanResult) + Send>;

#[derive(Clone, Copy)]
struct Stamp {
    revision: u64,
    mtime: Option<SystemTime>,
}

struct Requests {
    stamp: Stamp,
    callbacks: Vec<Completion>,
    has_parent: bool,
    // A separately requested descendant can finish before this walk
    // reaches it. Keep its full result only for this pass.
    early_results: FxHashMap<PathBuf, (Stamp, ScanResult)>,
}

impl Requests {
    fn new(stamp: Stamp) -> Self {
        Self {
            stamp,
            callbacks: Vec::new(),
            has_parent: false,
            early_results: FxHashMap::default(),
        }
    }

    fn subscribe(&mut self, from_parent: bool, done: Completion) {
        self.has_parent |= from_parent;
        self.callbacks.push(done);
    }
}

struct DirectoryJob {
    current: Requests,
    next: Option<Requests>,
}

struct PendingDirectory {
    children_left: usize,
    totals: Totals,
}

pub struct SizeEngine {
    pool: ThreadPool,
    jobs: Mutex<FxHashMap<PathBuf, DirectoryJob>>,
    #[cfg(test)]
    reads: std::sync::atomic::AtomicU64,
}

impl SizeEngine {
    pub fn new() -> Arc<Self> {
        Self::with_threads(std::thread::available_parallelism().map_or(4, |n| n.get()))
    }

    fn with_threads(threads: usize) -> Arc<Self> {
        let pool = ThreadPoolBuilder::new()
            .num_threads(threads)
            .thread_name(|i| format!("space-size-{i}"))
            .build()
            .expect("build rayon pool");
        Arc::new(Self {
            pool,
            jobs: Mutex::default(),
            #[cfg(test)]
            reads: Default::default(),
        })
    }

    pub fn compute_root(
        self: &Arc<Self>,
        dir: PathBuf,
        done: impl FnOnce(SizeState, Option<SystemTime>) + Send + 'static,
    ) {
        let path = match fs::canonicalize(dir) {
            Ok(path) => path,
            Err(error) => return done(SizeState::Unknown(error.kind()), None),
        };
        let mtime = fs::metadata(&path).ok().and_then(|m| m.modified().ok());
        self.request(
            path,
            mtime,
            None,
            Box::new(move |result| match result {
                Ok(total) => done(SizeState::Known(total.bytes), total.newest),
                Err(kind) => done(SizeState::Unknown(kind), None),
            }),
        );
    }

    /// A parent needs inode identities, while a display request only needs
    /// bytes. An explicit refresh carries its minimum revision down the tree.
    fn request(
        self: &Arc<Self>,
        path: PathBuf,
        mtime: Option<SystemTime>,
        parent_revision: Option<u64>,
        done: Completion,
    ) {
        let mut jobs = self.jobs.lock().unwrap();
        let cache = CACHE.lock().unwrap();
        let revision = parent_revision
            .unwrap_or_default()
            .max(cache.invalidated.get(&path).copied().unwrap_or_default());
        let stamp = Stamp { revision, mtime };
        if let Some(job) = jobs.get_mut(&path) {
            let batch = if job.next.is_none()
                && job.current.stamp.revision >= revision
                && job.current.stamp.mtime == mtime
            {
                &mut job.current
            } else {
                let next = job.next.get_or_insert_with(|| Requests::new(stamp));
                next.stamp = Stamp {
                    revision: revision.max(next.stamp.revision),
                    mtime,
                };
                next
            };
            batch.subscribe(parent_revision.is_some(), done);
            return;
        }
        if parent_revision.is_none()
            && let Some(agg) = cache.entries.get(&path)
            && agg.fresh_at(mtime)
        {
            let total = Totals {
                bytes: agg.size,
                newest: agg.recursive_mtime,
                ..Totals::default()
            };
            drop(cache);
            drop(jobs);
            done(Ok(Arc::new(total)));
            return;
        }
        drop(cache);
        if parent_revision.is_some() {
            let early = path
                .ancestors()
                .skip(1)
                .find_map(|ancestor| jobs.get_mut(ancestor)?.current.early_results.remove(&path));
            if let Some((previous, result)) = early
                && previous.revision >= revision
                && previous.mtime == mtime
            {
                drop(jobs);
                done(result);
                return;
            }
        }
        let mut current = Requests::new(stamp);
        current.subscribe(parent_revision.is_some(), done);
        jobs.insert(
            path.clone(),
            DirectoryJob {
                current,
                next: None,
            },
        );
        drop(jobs);
        self.schedule(path, stamp);
    }

    fn schedule(self: &Arc<Self>, path: PathBuf, stamp: Stamp) {
        let engine = self.clone();
        self.pool.spawn(move || engine.read_directory(path, stamp));
    }

    fn read_directory(self: &Arc<Self>, path: PathBuf, stamp: Stamp) {
        #[cfg(test)]
        self.reads
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let entries = match fs::read_dir(&path) {
            Ok(entries) => entries,
            Err(err) => return self.finish(path, stamp, Err(err.kind())),
        };
        let mut totals = Totals {
            newest: stamp.mtime,
            ..Totals::default()
        };
        let mut children = Vec::new();
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                let path = entry.path();
                // Windows directory enumeration can return an older mtime.
                // Read the cache stamp the same way as lookup_cached.
                let modified = fs::metadata(&path).ok().and_then(|m| m.modified().ok());
                totals.newest = totals.newest.max(modified);
                children.push((path, modified));
            } else if kind.is_file()
                && let Ok(meta) = entry.metadata()
            {
                totals.add_file(&meta);
            }
        }
        if children.is_empty() {
            return self.finish(path, stamp, Ok(Arc::new(totals)));
        }

        let pending = Arc::new(Mutex::new(PendingDirectory {
            children_left: children.len(),
            totals,
        }));
        for (child, mtime) in children {
            let pending = pending.clone();
            let engine = self.clone();
            let parent = path.clone();
            self.request(
                child,
                mtime,
                Some(stamp.revision),
                Box::new(move |result| {
                    let mut pending = pending.lock().unwrap();
                    // Unreadable children contribute no bytes to the parent.
                    if let Ok(child) = result {
                        pending.totals.merge(Arc::unwrap_or_clone(child));
                    }
                    pending.children_left -= 1;
                    if pending.children_left == 0 {
                        let totals = std::mem::take(&mut pending.totals);
                        drop(pending);
                        // Queue the rollup so a deep chain of last children
                        // does not complete recursively on one worker stack.
                        let rollup = engine.clone();
                        engine
                            .pool
                            .spawn(move || rollup.finish(parent, stamp, Ok(Arc::new(totals))));
                    }
                }),
            );
        }
    }

    fn finish(self: &Arc<Self>, path: PathBuf, stamp: Stamp, result: ScanResult) {
        let mut jobs = self.jobs.lock().unwrap();
        if let Ok(total) = &result
            && let Some(own_mtime) = stamp.mtime
        {
            let agg = CachedAgg {
                own_mtime,
                size: total.bytes,
                recursive_mtime: total.newest,
            };
            let mut cache = CACHE.lock().unwrap();
            if cache
                .invalidated
                .get(&path)
                .is_none_or(|&r| r <= stamp.revision)
                && cache
                    .entries
                    .insert(path.clone(), agg)
                    .is_some_and(|p| p.size != agg.size)
            {
                for parent in path.ancestors().skip(1) {
                    if let Some(entry) = cache.entries.get_mut(parent) {
                        entry.recursive_mtime = None;
                    }
                }
            }
        }
        let job = jobs.get_mut(&path).unwrap();
        let next = job.next.take();
        let next_stamp = next.as_ref().map(|n| n.stamp);
        let finished = match next {
            Some(next) => std::mem::replace(&mut job.current, next),
            None => jobs.remove(&path).unwrap().current,
        };
        if !finished.has_parent {
            for ancestor in path.ancestors().skip(1) {
                if let Some(job) = jobs.get_mut(ancestor) {
                    job.current
                        .early_results
                        .insert(path.clone(), (stamp, result.clone()));
                    break;
                }
            }
        }
        drop(jobs);
        let mut callbacks = finished.callbacks.into_iter();
        if let Some(last) = callbacks.next_back() {
            for callback in callbacks {
                callback(result.clone());
            }
            last(result);
        }
        if let Some(next) = next_stamp {
            self.schedule(path, next);
        }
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
    let fresh = agg.fresh_at(Some(current_mtime));
    fresh.then_some((canon, agg))
}

/// Synchronous cache probe for callers that need just the size. Returns
/// `None` on a cache miss or any I/O error reading the directory's
/// mtime. Does not schedule a walk; use [`SizeEngine::compute_root`] if a
/// miss should trigger background work.
pub fn lookup_cached_size(dir: &Path) -> Option<u64> {
    lookup_cached(dir).map(|(_, agg)| agg.size)
}

/// Synchronous cache probe returning `(size, recursive_mtime)`. Mirrors
/// the payload delivered by [`SizeEngine::compute_root`] on a cache hit. Callers that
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::Ordering;

    #[test]
    fn missing_root_reports_not_found() {
        let parent = tempfile::tempdir().unwrap();
        let engine = SizeEngine::new();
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
        let engine = SizeEngine::with_threads(1);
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
        let engine = SizeEngine::with_threads(1);
        for _ in 0..2 {
            let (send, receive) = std::sync::mpsc::channel();
            engine.compute_root(PathBuf::from(&root), move |state, _| {
                send.send(state).unwrap()
            });
            assert_eq!(
                receive
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .unwrap(),
                SizeState::Known(0)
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

        let cold = run_once(&engine, &root);
        assert_eq!(
            cold.root_total,
            Some(expected),
            "cold walk should report the full {} bytes",
            expected
        );

        let warm = run_once(&engine, &root);
        assert_eq!(
            warm.root_total,
            Some(expected),
            "warm walk must still emit SizeState::Known({})",
            expected
        );

        assert_eq!(cold.dirs_seen, 3);
        assert_eq!(
            warm.dirs_seen, 0,
            "a warm root should complete without opening any directories"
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

    #[test]
    fn overlapping_parent_and_child_each_read_once_in_either_order() {
        for child_first in [true, false] {
            let home = tempfile::tempdir().unwrap();
            let downloads = home.path().join("Downloads");
            fs::create_dir(&downloads).unwrap();
            let file = downloads.join("data");
            fs::write(&file, [7; 8192]).unwrap();
            #[cfg(unix)]
            fs::hard_link(&file, home.path().join("second-link")).unwrap();
            let bytes = on_disk_bytes(&fs::metadata(&file).unwrap());
            let engine = SizeEngine::with_threads(1);
            let (send, receive) = std::sync::mpsc::channel();

            // The only worker queues both before either begins. One order
            // exercises joining a job, the other collecting an early result.
            engine.pool.install(|| {
                let mut paths = [downloads.as_path(), home.path()];
                if !child_first {
                    paths.reverse();
                }
                for path in paths {
                    let send = send.clone();
                    engine.compute_root(path.to_owned(), move |state, _| send.send(state).unwrap());
                }
            });
            for _ in 0..2 {
                assert_eq!(
                    receive
                        .recv_timeout(std::time::Duration::from_secs(5))
                        .unwrap(),
                    SizeState::Known(bytes)
                );
            }
            assert_eq!(engine.reads.load(Ordering::Relaxed), 2);
            assert_eq!(lookup_cached_size(&downloads), Some(bytes));
            assert_eq!(lookup_cached_size(home.path()), Some(bytes));
        }
    }

    #[test]
    fn parent_refresh_requires_a_newer_child_pass() {
        let home = tempfile::tempdir().unwrap();
        let downloads = home.path().join("Downloads");
        fs::create_dir(&downloads).unwrap();
        let file = downloads.join("data");
        fs::write(&file, []).unwrap();
        let engine = SizeEngine::with_threads(1);
        let (send, receive) = std::sync::mpsc::channel();
        engine.pool.install(|| {
            let first = send.clone();
            engine.compute_root(downloads, move |state, _| {
                fs::write(file, [1; 8192]).unwrap();
                first.send(state).unwrap();
            });
            invalidate_ancestors_of_paths([home.path()]);
            engine.compute_root(home.path().to_owned(), move |state, _| {
                send.send(state).unwrap()
            });
        });
        let next = || {
            receive
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap()
        };
        assert_eq!(next(), SizeState::Known(0));
        let expected = on_disk_bytes(&fs::metadata(home.path().join("Downloads/data")).unwrap());
        assert_eq!(next(), SizeState::Known(expected));
        assert_eq!(engine.reads.load(Ordering::Relaxed), 3);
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
        let run = run_once(&engine, &root);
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
        let run = run_once(&engine, &root);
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
        assert_eq!(run_once(&engine, &root).root_total, Some(expected));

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

        let run = run_once(&engine, &root);
        assert_eq!(run.root_total, Some(expected + new_bytes));
        assert!(
            run.dirs_seen > 0,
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
        assert_eq!(run_once(&engine, &root).root_total, Some(expected));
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
        assert_eq!(run_once(&engine, &root).root_total, Some(expected));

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

        let run = run_once(&engine, &root);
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
        assert_eq!(run_once(&engine, &root).root_total, Some(expected));

        // An external mutation shrinks `inner`; nobody called invalidate,
        // so `sub` and `root` still look fresh to the cache.
        let victim = root.join("sub/inner/c.bin");
        let victim_bytes = on_disk_bytes(&std::fs::metadata(&victim).unwrap());
        wait_for_mtime_granularity();
        std::fs::remove_file(&victim).unwrap();
        let inner = root.join("sub/inner");

        // Walking the changed dir (analogue of the trash-dir walk) must
        // stale its ancestors: their totals embed the pre-delete size.
        assert_eq!(run_once(&engine, &inner).root_total, Some(0));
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

        let run = run_once(&engine, &root);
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
        assert_eq!(run_once(&engine, &root).root_total, Some(expected));
        assert!(
            lookup_cached_total(&root.join("sub")).is_some(),
            "a newly scanned child must be fresh before the re-walk"
        );

        let inner = std::fs::canonicalize(root.join("sub/inner")).unwrap();
        let inner_size = on_disk_bytes(&std::fs::metadata(root.join("sub/inner/c.bin")).unwrap());
        {
            let mut cache = CACHE.lock().unwrap();
            cache.entries.get_mut(&inner).unwrap().recursive_mtime = None;
        }
        assert!(lookup_cached_total(&inner).is_none());

        let run = run_once(&engine, &inner);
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
        assert_eq!(run_once(&engine, &root).root_total, Some(expected));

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
            run_once(&engine, &root).root_total,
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
        let run = run_once(&engine, Path::new(&path));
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

        let cold = run_once(&engine, &home);
        eprintln!(
            "COLD: {:?}, total={}, dirs_seen={}",
            cold.elapsed,
            cold.root_total
                .map(|n| format!("{} bytes", n))
                .unwrap_or_else(|| "UNKNOWN".into()),
            cold.dirs_seen,
        );

        let warm = run_once(&engine, &home);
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

    fn run_once(engine: &Arc<SizeEngine>, dir: &Path) -> BenchRun {
        let before = engine.reads.load(Ordering::Relaxed);
        let start = std::time::Instant::now();
        let (send, receive) = std::sync::mpsc::channel();
        engine.compute_root(dir.to_path_buf(), move |state, time| {
            send.send((state, time)).unwrap()
        });
        let (state, root_recursive_mtime) = receive.recv().unwrap();
        BenchRun {
            elapsed: start.elapsed(),
            root_total: match state {
                SizeState::Known(bytes) => Some(bytes),
                _ => None,
            },
            root_recursive_mtime,
            dirs_seen: engine.reads.load(Ordering::Relaxed) - before,
        }
    }
}
