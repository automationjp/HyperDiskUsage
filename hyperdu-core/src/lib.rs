//! Reusable disk-usage scanning for Rust applications.
//!
//! `hyperdu-core` can be embedded directly in a Rust application. It is
//! independent of the `hyperdu` CLI and MCP surface and the `hyperdu-gui`
//! front end; those are consumers of this crate, not requirements for it.
//!
//! Start with [`Options`] (or [`OptionsBuilder`]) and [`scan_directory`]. The
//! batch API returns a [`StatMap`] keyed by directory path. For UI-like
//! consumers, [`scan_directory_mode`] with [`ScanMode::Interactive`] delivers
//! [`ScanEvent::RootListed`] followed by [`ScanEvent::ChildCompleted`] events
//! for normal directory enumeration and ends with [`ScanEvent::Finished`] on success.
//! An eligible successful MFT result emits [`ScanEvent::BatchFallback`] and
//! [`ScanEvent::BatchCompleted`] instead; cooperative cancellation emits
//! [`ScanEvent::Cancelled`], and fatal setup failures return an error.
//!
//! Clone [`Options::cancel`] before a scan to share its `Arc<AtomicBool>` with
//! another thread. The scan observes that cooperative cancellation flag. Set
//! [`Options::progress_every`] and attach [`ProgressCallback`] or
//! [`ProgressSampleCallback`] for count or sample updates.
//!
//! The [`report`] module writes rows with [`report::write_json`] and
//! [`report::write_csv`]. Persistent directory aggregates use
//! [`index::Index`], while [`volume::list`] and [`volume::total_free`] expose
//! filesystem capacity.
//!
//! # Example
//!
//! This example uses a temporary directory, so it scans only the fixture it
//! creates and can run as a doctest on every supported platform.
//!
//! ```
//! use std::{
//!     fs,
//!     sync::{atomic::{AtomicBool, Ordering}, Arc},
//! };
//! use hyperdu_core::{scan_directory, Options};
//! # use tempfile::tempdir;
//! # fn main() -> anyhow::Result<()> {
//! let root = tempdir()?;
//! fs::write(root.path().join("sample.bin"), b"hyperdu")?;
//!
//! let cancel = Arc::new(AtomicBool::new(false));
//! let mut options = Options::default();
//! options.cancel = cancel.clone();
//! let result = scan_directory(root.path(), &options)?;
//!
//! let total = result.get(root.path()).expect("root total");
//! assert_eq!(total.logical, 7);
//! assert_eq!(total.files, 1);
//! assert!(!cancel.load(Ordering::Relaxed));
//! # Ok(())
//! # }
//! ```

#[cfg(feature = "mimalloc")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

use std::{
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        Arc,
    },
};

use ahash::AHashMap as HashMap;
use aho_corasick::AhoCorasick;
use anyhow::{anyhow, Result};
use crossbeam_deque::Worker;
use crossbeam_utils::Backoff;
use dashmap::DashMap;
use globset::{Glob, GlobSet, GlobSetBuilder};
use regex::RegexSet;
use serde::Serialize;

pub mod classify;
mod common_ops;
mod error_handling;
mod filters; // centralize filter helpers
pub mod fs_strategy;
/// Directory-level aggregates for the persistent index (#16). Aggregates and
/// storage are implemented; inotify integration awaits a product decision.
/// See `docs/design/persistent-index.md`.
pub mod index;
mod interactive;
pub mod memory_pool;
mod options; // for OptionsBuilder
mod platform;
pub mod reclaimable;
pub mod report;
mod rollup;
mod scanner; // FileSystemScanner + platform default
mod scheduler;
/// Capacity of the volume a path sits on -- the other half of "what is using
/// space", without which a size means nothing.
pub mod volume;

pub use options::{
    CompatConfig, FilterConfig, OptionsBuilder, OutputConfig, PerformanceConfig, WindowsConfig,
};
#[cfg(feature = "rayon-par")]
pub use scanner::auto_parallel_scan;
#[cfg(feature = "rayon-par")]
pub use scanner::parallel_scan;
pub use scanner::{platform_scanner, FileSystemScanner, PlatformScanner};
pub(crate) use scheduler::{Job, Scheduler};

pub(crate) use crate::filters::path_excluded;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompatMode {
    HyperDU,
    GnuBasic,
    GnuStrict,
    PosixStrict,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HeuristicsMode {
    Auto,
    OuterOnly,
    InnerOnly,
}

/// How directory results are delivered to an interactive caller.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ScanMode {
    Batch,
    #[default]
    Interactive,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BatchFallbackReason {
    Mft,
}

/// Owned results from one scan. Recoverable errors use `Options::error_report`.
#[derive(Debug)]
pub enum ScanEvent {
    RootListed {
        root: PathBuf,
        directories: Vec<PathBuf>,
        direct_files: Stat,
    },
    ChildCompleted {
        root: PathBuf,
        map: StatMap,
    },
    BatchFallback {
        reason: BatchFallbackReason,
    },
    BatchCompleted {
        map: StatMap,
    },
    Finished,
    Cancelled,
}

struct DeferredDirs(std::sync::Mutex<Vec<PathBuf>>);

#[derive(Clone, Copy, Default)]
struct WorkerControl<'a> {
    deferred: Option<&'a DeferredDirs>,
    abort: Option<&'a AtomicBool>,
}

/// Called with the running file count as a scan progresses.
pub type ProgressCallback = Arc<dyn Fn(u64) + Send + Sync + 'static>;

/// A file the scan happened to be looking at when a progress tick fired.
///
/// The sizes come from metadata the scan already read. Callers must not stat
/// the path again: doing so doubled the metadata I/O of every progress tick,
/// on a path chosen essentially at random.
pub struct ProgressSample<'a> {
    pub path: &'a Path,
    /// Size the filesystem reports for the file.
    pub logical: u64,
    /// Space actually allocated, or the logical size when physical sizes are
    /// not being computed.
    pub physical: u64,
}

/// Counters a caller can poll to estimate how much of a scan is done.
///
/// Updated only while installed as [`Options::progress_counters`]; none of them
/// is a percentage on its own, the caller picks the one whose total it knows.
#[derive(Debug, Default)]
pub struct ProgressCounters {
    /// Allocated bytes of the files accounted so far.
    pub bytes: AtomicU64,
    /// Directories at depth 1 and 2 discovered so far.
    pub dirs_total: AtomicU64,
    /// Those whose whole subtree is finished.
    pub dirs_done: AtomicU64,
    /// `$MFT` records read, and the records in the table (0 unless an MFT
    /// read started).
    pub mft_records: AtomicU64,
    pub mft_records_total: AtomicU64,
}

/// A depth-1 or depth-2 directory whose completion [`ProgressCounters`] counts.
#[doc(hidden)]
#[derive(Debug)]
pub struct ProgressUnit {
    /// Its own jobs still queued or running, plus, for depth 1, the depth-2
    /// directories below it not yet finished.
    pending: AtomicU64,
    parent: Option<Arc<ProgressUnit>>,
}

impl ProgressUnit {
    fn new(parent: Option<Arc<ProgressUnit>>) -> Arc<Self> {
        if let Some(p) = &parent {
            p.pending.fetch_add(1, Ordering::Relaxed);
        }
        Arc::new(Self {
            pending: AtomicU64::new(1),
            parent,
        })
    }

    fn join(self: &Arc<Self>) -> Arc<Self> {
        self.pending.fetch_add(1, Ordering::Relaxed);
        self.clone()
    }

    /// One pending item is through; a depth-1 directory therefore finishes
    /// only after every depth-2 directory below it has.
    fn finish(&self, counters: &ProgressCounters) {
        if self.pending.fetch_sub(1, Ordering::AcqRel) == 1 {
            counters.dirs_done.fetch_add(1, Ordering::Relaxed);
            if let Some(p) = &self.parent {
                p.finish(counters);
            }
        }
    }
}

/// Called occasionally with a sample file, to show what a scan is working on.
pub type ProgressSampleCallback = Arc<dyn Fn(&ProgressSample<'_>) + Send + Sync + 'static>;

/// How hard a scan may lean on the storage.
///
/// Orthogonal to [`CompatMode`], which decides what the numbers mean, and to
/// the CLI's `--perf`, which trades accuracy for speed. This decides how much
/// I/O the scan is willing to cause on the way to the same answer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum IoProfile {
    /// Take everything the hardware will give.
    Throughput,
    /// Correct answers without deliberately warming the page cache.
    #[default]
    Balanced,
    /// Stay out of the way of whatever else is using the disk: no readahead,
    /// few workers, and no splitting of large directories.
    Gentle,
}

/// Called with a formatted message for every error a scan runs into.
pub type ErrorReporter = Arc<dyn Fn(&str) + Send + Sync + 'static>;

#[derive(Default, Clone, Copy, Serialize, Debug)]
pub struct Stat {
    pub logical: u64,
    pub physical: u64,
    pub files: u64,
}

impl Stat {
    #[inline]
    pub(crate) fn add(&mut self, other: &Stat) {
        self.logical += other.logical;
        self.physical += other.physical;
        self.files += other.files;
    }
}

#[derive(Clone)]
pub struct Options {
    pub exclude_contains: Vec<String>,
    /// Stop descending past this depth, counting the root as 0. `0` = unlimited.
    ///
    /// This prunes the *walk*, so everything below the cut is missing from the
    /// totals too -- a pruned scan answers "what is in the top N levels", not
    /// "how big is this tree". Callers that only want to shorten the *report*
    /// must scan with `prune_depth: 0` and filter the resulting map by depth;
    /// that is what the CLI's `--max-depth` does, matching GNU du.
    pub prune_depth: u32,
    pub min_file_size: u64, // bytes
    pub follow_links: bool,
    pub threads: usize,
    pub progress_every: u64, // 0 = disabled
    pub progress_callback: Option<ProgressCallback>,
    pub progress_sample_callback: Option<ProgressSampleCallback>,
    pub progress_counters: Option<Arc<ProgressCounters>>,
    pub compute_physical: bool, // if false, use logical size as physical (faster)
    pub dir_yield_every: Arc<AtomicUsize>, // 0 = no yielding; split large dirs every N entries
    pub approximate_sizes: bool, // if true and compute_physical=false, estimate regular file size (e.g., 4KiB) to avoid statx
    pub cancel: Arc<AtomicBool>, // cooperative cancellation
    pub exclude_ac: Option<AhoCorasick>,
    pub exclude_regex: Vec<String>,
    pub exclude_glob: Vec<String>,
    pub exclude_regex_set: Option<RegexSet>,
    pub exclude_glob_set: Option<GlobSet>,
    /// Compiled by the scan bootstrap: `exclude_contains` as UTF-16 for name-level
    /// matching on Windows without per-entry string conversion.
    #[doc(hidden)]
    pub exclude_contains_w: Vec<Vec<u16>>,
    /// Compiled by the scan bootstrap: true when any filter needs the full path
    /// (glob/regex present, or a contains-pattern includes a path separator).
    /// When false, backends may skip building child paths for files entirely.
    #[doc(hidden)]
    pub needs_path_filter: bool,
    /// Filled in by the scan bootstrap: identifier of the filesystem holding the
    /// scan root, as the platform reports it (packed `dev_t` on Linux, volume
    /// serial on Windows). `--one-file-system` compares against this rather than
    /// against each parent, which is what GNU du means by "the starting point".
    #[doc(hidden)]
    pub root_fs_id: u64,
    /// Scan-local volume shortcut; zero disables reuse after a reparse directory.
    #[cfg(windows)]
    #[doc(hidden)]
    pub windows_root_volume: Option<Arc<AtomicU64>>,
    /// Filled in by the scan bootstrap: `windows_root_volume` is NTFS, so a
    /// directory listing that leaves ample room in its first reply is complete.
    #[cfg(windows)]
    #[doc(hidden)]
    pub windows_root_ntfs: bool,
    /// How much I/O the scan may cause. See [`IoProfile`].
    pub io_profile: IoProfile,
    /// Ask the kernel to read ahead of the scan. `None` lets the profile decide.
    /// Readahead shortens latency but raises total bytes read, so it is off
    /// unless asked for.
    pub prefetch: Option<bool>,
    /// Resolved by the scan bootstrap from `prefetch` and `io_profile`.
    #[doc(hidden)]
    pub io_prefetch: bool,
    /// getdents64 buffer size in bytes (Linux). Set per scan by
    /// [`fs_strategy`], because the best size depends on the filesystem. Held
    /// here rather than in an environment variable so two scans of different
    /// filesystems in one process do not fight over a single global.
    pub getdents_buf_bytes: usize,
    // Compatibility and correctness knobs
    pub compat_mode: CompatMode,
    pub count_hardlinks: bool, // if true, count hardlinks as separate (non-GNU). Default false = dedupe hardlinks like GNU du
    pub inode_cache: Option<Arc<DashMap<(u64, u64), ()>>>, // (dev, ino)
    pub error_count: Arc<AtomicU64>,
    pub error_report: Option<ErrorReporter>,
    pub one_file_system: bool,
    pub visited_bloom: Option<Arc<Bloom>>, // fast pre-check
    pub visited_dirs: Option<Arc<DashMap<(u64, u64), ()>>>, // loop detection when following links
    // Keep progress lightweight: we intentionally do not accumulate sizes per-file here.
    pub heuristics_mode: HeuristicsMode,
    pub prefer_inner_rayon: bool,
    /// Legacy Windows knob, kept for configuration compatibility. The Windows
    /// backend now obtains file ids and allocation sizes from directory
    /// enumeration and never opens per-file handles, so this has no effect.
    pub win_allow_handle: bool,
    /// Legacy Windows knob (see `win_allow_handle`). No effect.
    pub win_handle_sample_every: u64,
    /// Read the volume's `$MFT` directly instead of enumerating directories
    /// (Windows/NTFS only).
    ///
    /// Opt-in, and never a default: it needs administrator rights, and it
    /// reports the volume's own view rather than the one a user sees through
    /// the filesystem. When it cannot be used -- not elevated, not NTFS, not a
    /// whole volume, or the parse fails -- the scan falls back to enumeration
    /// rather than returning a partial answer.
    pub use_mft: bool,
}

impl std::fmt::Debug for Options {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Options")
            .field("exclude_contains", &self.exclude_contains)
            .field("prune_depth", &self.prune_depth)
            .field("min_file_size", &self.min_file_size)
            .field("follow_links", &self.follow_links)
            .field("threads", &self.threads)
            .field("progress_every", &self.progress_every)
            .finish()
    }
}

impl Default for Options {
    fn default() -> Self {
        let threads_default = default_threads();
        Self {
            // Nothing is excluded by default. A disk-usage tool that silently
            // drops directories misreports where the space went, and the old
            // defaults matched by substring: ".git" also swallowed ".github".
            // Pass --exclude .git,node_modules,target for the previous behaviour.
            exclude_contains: Vec::new(),
            prune_depth: 0,
            min_file_size: 0,
            follow_links: false,
            threads: threads_default,
            progress_every: 0,
            progress_callback: None,
            progress_sample_callback: None,
            progress_counters: None,
            io_profile: IoProfile::default(),
            prefetch: None,
            io_prefetch: false,
            getdents_buf_bytes: default_getdents_buf_bytes(),
            compute_physical: true,
            dir_yield_every: Arc::new(AtomicUsize::new(
                std::env::var("HYPERDU_DIR_YIELD_EVERY")
                    .ok()
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0),
            )),
            approximate_sizes: false,
            exclude_ac: None,
            exclude_regex: Vec::new(),
            exclude_glob: Vec::new(),
            exclude_regex_set: None,
            exclude_glob_set: None,
            exclude_contains_w: Vec::new(),
            needs_path_filter: false,
            root_fs_id: 0,
            #[cfg(windows)]
            windows_root_volume: None,
            #[cfg(windows)]
            windows_root_ntfs: false,
            compat_mode: CompatMode::HyperDU,
            count_hardlinks: false,
            inode_cache: None,
            error_count: Arc::new(AtomicU64::new(0)),
            error_report: None,
            one_file_system: false,
            visited_bloom: None,
            visited_dirs: None,
            cancel: Arc::new(AtomicBool::new(false)),
            heuristics_mode: HeuristicsMode::Auto,
            prefer_inner_rayon: false,
            win_allow_handle: false,
            win_handle_sample_every: 64,
            use_mft: false,
        }
    }
}

// Lightweight Bloom filter for (dev,ino) pairs to reduce HashMap lookups
pub struct Bloom {
    mask: usize,
    bits: Box<[AtomicU64]>,
}
impl Bloom {
    pub fn with_bits(n_bits: usize) -> Self {
        let n = n_bits.next_power_of_two().max(1 << 20); // at least ~1M bits
        let words = n.div_ceil(64);
        let mut v: Vec<AtomicU64> = Vec::with_capacity(words);
        v.resize_with(words, || AtomicU64::new(0));
        Self {
            mask: n - 1,
            bits: v.into_boxed_slice(),
        }
    }
    #[inline(always)]
    fn h(x: u128) -> (usize, u64) {
        // simple mix
        let mut v = x ^ (x >> 33);
        v = v.wrapping_mul(0xff51afd7ed558ccd);
        let idx = (v >> 6) as usize;
        let bit = (1u64) << (v as u32 & 63);
        (idx, bit)
    }
    #[inline(always)]
    pub fn test_and_set(&self, dev: u64, ino: u64) -> bool {
        let key = ((dev as u128) << 64) | (ino as u128);
        let (i1, b1) = Self::h(key);
        let (i2, b2) = Self::h(key.rotate_left(17));
        let i1 = i1 & self.mask;
        let i2 = i2 & self.mask;
        let w1 = &self.bits[i1 / 64];
        let w2 = &self.bits[i2 / 64];
        let old1 = w1.fetch_or(b1, Ordering::Relaxed);
        let old2 = w2.fetch_or(b2, Ordering::Relaxed);
        (old1 & b1 != 0) & (old2 & b2 != 0)
    }
}

pub type StatMap = HashMap<PathBuf, Stat>;

/// Default number of worker threads.
///
/// Walking a tree is dominated by blocking metadata syscalls rather than by
/// computation, and a thread waiting inside `statx` holds no CPU. Running more
/// workers than cores therefore raises the number of requests the storage sees
/// at once, which is exactly what a cold scan is limited by.
///
/// Measured on 2 vCPU / gp3 against a Linux kernel checkout (95,953 files),
/// best of two cold runs and five warm runs:
///
/// | threads      | cold    | warm  |
/// |--------------|---------|-------|
/// | 1            | 4483 ms | 273 ms|
/// | 2 (one/core) | 2321 ms | 212 ms|
/// | 8 (this)     |  855 ms | 217 ms|
/// | 32           |  862 ms | 236 ms|
///
/// A warm scan gives up a few percent to the extra threads, and a very small
/// tree pays the spawn cost of roughly 0.3 ms per thread, so the multiplier is
/// capped. Set `Options::threads` when a specific count is wanted.
/// Cycle detection is active: links are followed and a visited set exists.
#[inline]
pub(crate) fn follows_links(opt: &Options) -> bool {
    opt.follow_links && opt.visited_dirs.is_some()
}

/// Worker count for this scan: the requested number, capped by the I/O profile.
///
/// [`IoProfile::Gentle`] keeps at most two metadata requests in flight so the
/// scan does not monopolise a queue that other processes are sharing.
pub fn effective_threads(opt: &Options) -> usize {
    let requested = opt.threads.max(1);
    match opt.io_profile {
        IoProfile::Gentle => requested.min(2),
        IoProfile::Balanced | IoProfile::Throughput => requested,
    }
}

/// Process-wide default getdents64 buffer size, overridable with
/// `HYPERDU_GETDENTS_BUF_KB`. A filesystem strategy may override it per scan.
pub fn default_getdents_buf_bytes() -> usize {
    std::env::var("HYPERDU_GETDENTS_BUF_KB")
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .map(|kb| kb.max(4) * 1024)
        .unwrap_or(128 * 1024) // NVMe/SSD friendly default
}

/// The `n` largest entries by physical size, descending.
///
/// `n == 0` means all of them. Ties break on the path, ascending, which is what
/// makes this reproducible: a `StatMap` is a `HashMap`, so equal-sized entries
/// came out in whatever order the iteration happened to take. Thirty
/// same-sized directories printed six different orderings across six runs of
/// the same command, which no caller can diff or script against.
///
/// The front-ends had drifted to two implementations of this, and only one of
/// them avoided sorting the whole map to find a handful of rows.
pub fn top_by_physical(map: StatMap, n: usize) -> Vec<(PathBuf, Stat)> {
    // Descending by size, then ascending by path.
    fn order(a: &(PathBuf, Stat), b: &(PathBuf, Stat)) -> std::cmp::Ordering {
        b.1.physical.cmp(&a.1.physical).then_with(|| a.0.cmp(&b.0))
    }

    // On smaller scans and broad selections one partition is cheaper.
    // 32K rows occupy 1.5 MiB on 64-bit targets. Require at least a 32x
    // reduction in candidate storage before doing repeated partitions.
    if map.len() >= 32 * 1024 && n > 1 && n <= map.len() / 64 {
        // For small limits, never materialize all the losing rows. The
        // current nth row bounds every later cutoff, including ties on path.
        // Keep that cutoff in place while collecting the next n challengers.
        let mut rows = map.into_iter();
        let mut best = Vec::with_capacity(2 * n);
        best.extend(rows.by_ref().take(2 * n));
        loop {
            best.select_nth_unstable_by(n - 1, order);
            best.truncate(n);
            for row in rows.by_ref() {
                if order(&row, &best[n - 1]).is_lt() {
                    best.push(row);
                    if best.len() == 2 * n {
                        break;
                    }
                }
            }
            if best.len() == n {
                break;
            }
        }
        best.sort_unstable_by(order);
        return best;
    }

    let mut v: Vec<(PathBuf, Stat)> = map.into_iter().collect();
    if n == 0 || v.len() <= n {
        v.sort_unstable_by(order);
        return v;
    }
    // Partition first so only the rows that will be printed get ordered; the
    // rest never need to be compared against each other.
    v.select_nth_unstable_by(n - 1, order);
    v.truncate(n);
    v.sort_unstable_by(order);
    v
}

/// Whether `opt`'s exclude configuration covers `path`.
///
/// The backends only test the children of a directory they are processing, never
/// the root they were handed. A front-end that enumerates a root itself has to
/// ask this before treating one of its entries as a new scan root, or the
/// exclusion silently does not apply at the top level: the GUI listed the root
/// with `read_dir` and passed each child directory to `scan_directory`, so
/// `--exclude node_modules` dropped a nested `node_modules` but scanned one
/// sitting directly under the root.
///
/// This is the rule the backends use: match the entry's own name unless a filter
/// genuinely needs the full path, so a root whose own path contains a pattern
/// does not exclude everything beneath it.
pub fn is_excluded(path: &std::path::Path, opt: &Options) -> bool {
    filters::entry_excluded(path, opt)
}

/// The `Stat` a scan backend records for one file, looked up by path.
///
/// For a caller that enumerates a directory itself and needs the same numbers
/// the scan would have produced. Deriving them from `std::fs::Metadata` does not
/// work: the allocated size is not on `Metadata` on Windows, and `len()` is the
/// logical size. Substituting the logical size reported a 10 KiB file at the
/// root as 10 KiB, next to the same file one level down at its allocated 64 KiB.
///
/// Returns `None` when the path cannot be stat'd or is not a regular file.
pub fn file_stat(path: &std::path::Path, opt: &Options) -> Option<Stat> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let logical = meta.len();
    let physical = if !opt.compute_physical {
        logical
    } else {
        allocated_size(path, &meta).unwrap_or(logical)
    };
    Some(Stat {
        logical,
        physical,
        files: 1,
    })
}

#[cfg(unix)]
fn allocated_size(_path: &std::path::Path, meta: &std::fs::Metadata) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    // Zero blocks is a real answer, not a missing one: a fully punched sparse
    // file occupies nothing and GNU du reports it as zero.
    Some(meta.blocks().saturating_mul(512))
}

#[cfg(windows)]
fn allocated_size(path: &std::path::Path, _meta: &std::fs::Metadata) -> Option<u64> {
    platform::allocated_size(path)
}

#[cfg(not(any(unix, windows)))]
fn allocated_size(_path: &std::path::Path, _meta: &std::fs::Metadata) -> Option<u64> {
    None
}

pub fn default_threads() -> usize {
    let cpus = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    (cpus * 4).clamp(4, 32)
}

/// Per-worker view of the scan. Constructed on the worker thread and handed to
/// backends by reference; expected to be fully inlined.
#[derive(Clone, Copy)]
pub struct ScanContext<'a> {
    pub(crate) options: &'a Options,
    pub(crate) sched: &'a Scheduler,
    pub(crate) local: &'a Worker<Job>,
    pub(crate) total_files: &'a AtomicU64,
    deferred: Option<&'a DeferredDirs>,
    unit: Option<&'a Arc<ProgressUnit>>,
}

#[derive(Clone, Copy)]
pub struct DirContext<'a> {
    pub dir: &'a Path,
    pub depth: u32,
    pub resume: Option<u64>,
    pub batch: Option<&'a scheduler::StatBatch>,
}

impl<'a> ScanContext<'a> {
    /// Schedule a discovered subdirectory. Goes to the calling worker's own
    /// deque; idle workers steal from it.
    #[inline]
    pub fn enqueue_dir(&self, path: PathBuf, depth: u32) {
        if depth == 1 {
            if let Some(deferred) = self.deferred {
                deferred
                    .0
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(path);
                return;
            }
        }
        self.sched.push_local(
            self.local,
            Job {
                dir: path,
                depth,
                resume: None,
                unit: self.child_unit(depth),
                stat_batch: None,
            },
        );
    }

    /// Depth 1 and 2 directories each start a unit of progress; deeper ones
    /// join the unit of the directory that found them.
    #[inline]
    fn child_unit(&self, depth: u32) -> Option<Arc<ProgressUnit>> {
        let counters = self.options.progress_counters.as_ref()?;
        if depth <= 2 {
            counters.dirs_total.fetch_add(1, Ordering::Relaxed);
            return Some(ProgressUnit::new(self.unit.cloned()));
        }
        self.unit.map(ProgressUnit::join)
    }

    /// Schedule the continuation of a large directory (high priority).
    #[inline]
    pub fn enqueue_resume(&self, path: PathBuf, depth: u32, resume: u64) {
        self.sched.push_high(Job {
            dir: path,
            depth,
            resume: Some(resume),
            unit: self.unit.map(ProgressUnit::join),
            stat_batch: None,
        });
    }

    /// Hand a batch of a large directory's files to whichever worker is free.
    #[inline]
    pub fn enqueue_stat_batch(&self, path: PathBuf, depth: u32, batch: scheduler::StatBatch) {
        self.sched.push_local(
            self.local,
            Job {
                dir: path,
                depth,
                resume: None,
                unit: self.unit.map(ProgressUnit::join),
                stat_batch: Some(Arc::new(batch)),
            },
        );
    }

    /// Progress for one file. The sample carries the sizes the caller already
    /// read, so reporting never costs another `stat`.
    #[inline]
    pub fn report_progress(&self, opt: &Options, sample: Option<(&Path, u64, u64)>) {
        crate::common_ops::report_file_progress(opt, self.total_files, sample);
    }

    /// Batched progress: account for `n` files at once. `sample` is only
    /// evaluated when a callback actually fires.
    #[inline]
    pub fn report_progress_batch(
        &self,
        opt: &Options,
        n: u64,
        bytes: u64,
        sample: impl FnOnce() -> (PathBuf, u64, u64),
    ) {
        crate::common_ops::report_files_batch(opt, self.total_files, n, bytes, sample);
    }
}

/// Validate user-provided patterns before starting a scan.
pub fn validate_options(opt: &Options) -> Result<()> {
    RegexSet::new(&opt.exclude_regex)?;
    for pattern in &opt.exclude_glob {
        Glob::new(pattern)?;
    }
    Ok(())
}

/// Turn the exclude patterns on `opt` into the matchers the scan uses.
///
/// [`scan_directory`] does this to its own copy, so a caller that only scans
/// never needs it. A caller that also asks [`is_excluded`] does: the matchers
/// and `needs_path_filter` are what that answer is read from, and on a
/// hand-built `Options` they are still empty. [`OptionsBuilder::build`] already
/// calls this, so options built that way are ready.
#[inline]
pub fn compile_filters_in_place(opt: &mut Options) {
    // Empty patterns must be dropped: an empty needle matches at every position,
    // which would exclude the whole tree.
    let pats: Vec<&str> = opt
        .exclude_contains
        .iter()
        .filter(|s| !s.is_empty())
        .map(|s| s.as_str())
        .collect();
    opt.exclude_ac = if pats.is_empty() {
        None
    } else {
        AhoCorasick::new(&pats).ok()
    };
    if !opt.exclude_regex.is_empty() {
        if let Ok(rs) = RegexSet::new(&opt.exclude_regex) {
            opt.exclude_regex_set = Some(rs);
        }
    } else {
        opt.exclude_regex_set = None;
    }
    if !opt.exclude_glob.is_empty() {
        let mut b = GlobSetBuilder::new();
        for g in &opt.exclude_glob {
            if let Ok(gl) = Glob::new(g) {
                let _ = b.add(gl);
            }
        }
        if let Ok(gs) = b.build() {
            opt.exclude_glob_set = Some(gs);
        }
    } else {
        opt.exclude_glob_set = None;
    }
    opt.exclude_contains_w = opt
        .exclude_contains
        .iter()
        .filter(|s| !s.is_empty())
        .map(|s| s.encode_utf16().collect())
        .collect();
    let contains_has_separator = opt
        .exclude_contains
        .iter()
        .any(|s| s.bytes().any(|c| c == b'/' || c == b'\\'));
    opt.needs_path_filter =
        contains_has_separator || opt.exclude_glob_set.is_some() || opt.exclude_regex_set.is_some();
}

/// Scan several roots, overlapping the ones that sit on different devices.
///
/// Roots on the same device are scanned one after another: they share a queue
/// of physical reads, so overlapping them only adds seeking. Roots on different
/// devices have nothing in common and are scanned at the same time, which turns
/// the total for e.g. `C:\` plus `F:\` from a sum into a maximum.
///
/// Returns one entry per root in the order given, so a caller printing a report
/// per root does not have to re-order anything.
pub fn scan_roots(roots: &[PathBuf], opt: &Options) -> Vec<(PathBuf, Result<StatMap>)> {
    if roots.len() < 2 {
        return roots
            .iter()
            .map(|r| (r.clone(), scan_directory(r, opt)))
            .collect();
    }

    let groups = root_groups(
        roots.iter().map(|r| platform::filesystem_id(r)),
        effective_threads(opt),
    );
    scan_groups(roots, groups, |root| scan_directory(root, opt))
}

/// Preserve input order within each device. Roots without an identity (e.g.
/// missing paths) can overlap, but must not start one OS thread per error.
fn root_groups(devices: impl Iterator<Item = u64>, max_unknown: usize) -> Vec<Vec<usize>> {
    let mut known: HashMap<u64, usize> = HashMap::default();
    let mut unknown = Vec::new();
    let mut next = 0;
    let mut groups: Vec<Vec<usize>> = Vec::new();
    for (i, dev) in devices.enumerate() {
        let lane = if dev != 0 {
            *known.entry(dev).or_insert(groups.len())
        } else {
            if unknown.len() < max_unknown {
                unknown.push(groups.len());
            }
            let lane = unknown[next];
            next = (next + 1) % max_unknown;
            lane
        };
        if lane == groups.len() {
            groups.push(Vec::new());
        }
        groups[lane].push(i);
    }
    groups
}

fn scan_groups(
    roots: &[PathBuf],
    groups: Vec<Vec<usize>>,
    scan: impl Fn(&Path) -> Result<StatMap> + Sync,
) -> Vec<(PathBuf, Result<StatMap>)> {
    if groups.len() == 1 {
        // Common case: do not start a coordinator thread just to join it.
        return roots
            .iter()
            .map(|root| {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| scan(root)))
                    .unwrap_or_else(|_| Err(anyhow!("scan for {} failed", root.display())));
                (root.clone(), result)
            })
            .collect();
    }
    let mut out: Vec<Option<Result<StatMap>>> = (0..roots.len()).map(|_| None).collect();
    std::thread::scope(|scope| {
        let scan = &scan;
        let handles: Vec<_> = groups
            .into_iter()
            .map(|indices| {
                std::thread::Builder::new().spawn_scoped(scope, move || {
                    indices
                        .into_iter()
                        .map(|i| (i, scan(&roots[i])))
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        for handle in handles.into_iter().flatten() {
            // A failed group must not hide results from the remaining devices.
            if let Ok(results) = handle.join() {
                for (i, r) in results {
                    out[i] = Some(r);
                }
            }
        }
    });

    roots
        .iter()
        .cloned()
        .zip(out)
        .map(|(r, res)| {
            let res = res.unwrap_or_else(|| Err(anyhow!("scan thread for {} failed", r.display())));
            (r, res)
        })
        .collect()
}

#[cfg(test)]
mod device_tests {
    use super::*;

    #[test]
    fn unknown_devices_share_a_bounded_number_of_lanes() {
        let groups = root_groups([1, 0, 2, 0, 1, 0, 2, 0, 0].into_iter(), 2);
        assert_eq!(groups, [vec![0, 4], vec![1, 5, 8], vec![2, 6], vec![3, 7]]);
        assert_eq!(root_groups(std::iter::repeat_n(0, 10000), 3).len(), 3);
    }

    #[test]
    fn one_device_uses_the_calling_thread_and_preserves_input_order() {
        let caller = std::thread::current().id();
        let roots = ["second", "first", "second"].map(PathBuf::from);
        let groups = root_groups([11, 11, 11].into_iter(), 2);
        let result = scan_groups(&roots, groups, |_| {
            assert_eq!(std::thread::current().id(), caller);
            Ok(StatMap::default())
        });
        for ((path, result), expected) in result.into_iter().zip(roots) {
            assert_eq!(path, expected);
            assert!(result.is_ok());
        }
    }

    #[cfg(panic = "unwind")]
    #[test]
    fn a_failed_inline_scan_preserves_the_other_roots() {
        let roots = ["bad", "ok"].map(PathBuf::from);
        let groups = root_groups([1, 1].into_iter(), 2);
        let result = scan_groups(&roots, groups, |path| {
            assert_ne!(path, Path::new("bad"));
            Ok(StatMap::default())
        });
        assert!(result[0].1.is_err());
        assert!(result[1].1.is_ok());
    }

    #[cfg(panic = "unwind")]
    #[test]
    fn a_panicked_group_cannot_discard_other_devices() {
        let roots = ["bad", "ok", "also-ok"].map(PathBuf::from);
        let groups = root_groups([1, 2, 2].into_iter(), 2);
        let result = scan_groups(&roots, groups, |path| {
            assert_ne!(path, Path::new("bad"));
            Ok(StatMap::default())
        });
        assert!(result[0].1.is_err());
        assert!(result[1].1.is_ok());
        assert!(result[2].1.is_ok());
    }
}

/// Whether the MFT backend's platform, privilege and root preconditions apply.
///
/// This does not open or parse the volume and is not proof that an MFT scan
/// succeeded. Use [`try_scan_directory_via_mft`] when fallback must be excluded,
/// for example when comparing the MFT and enumeration backends.
pub fn mft_backend_applies(root: impl AsRef<Path>, opt: &Options) -> bool {
    platform::mft_backend_applies(root.as_ref(), opt)
}

/// Try the opt-in MFT backend without ever enumerating directories.
///
/// `Some` contains the MFT result, with the same child-to-parent rollup as
/// [`scan_directory`]. `None` means the backend is disabled, unavailable for
/// this platform/root/privilege level, uses unsupported enumeration options,
/// or could not complete its volume parse.
/// In particular, a successful eligibility check does not guarantee `Some`.
///
/// Set [`Options::use_mft`] to request this backend. This exposes the existing
/// MFT path, not additional support for per-file filters or link traversal.
/// Ordinary callers should use [`scan_directory`] to retain its safe fallback.
pub fn try_scan_directory_via_mft(root: impl AsRef<Path>, opt: &Options) -> Option<StatMap> {
    platform::scan_volume_via_mft(root.as_ref(), opt).map(rollup::rollup_child_to_parent)
}

pub fn scan_directory(root: impl AsRef<Path>, opt: &Options) -> Result<StatMap> {
    let root = root.as_ref();
    // The explicit MFT API owns rollup for both callers. Failure here retains
    // the ordinary scanner's fallback, but parity tests can require `Some`.
    if let Some(map) = try_scan_directory_via_mft(root, opt) {
        return Ok(map);
    }
    if opt.cancel.load(Ordering::Relaxed) {
        return Ok(StatMap::default());
    }

    // A synchronous, one-worker native scan has nothing to overlap with
    // a new thread. Keep callbacks, custom scanners and CPU affinity on
    // their usual worker threads. Bound scratch retained on the caller.
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    if effective_threads(opt) == 1
        && opt.progress_callback.is_none()
        && opt.progress_sample_callback.is_none()
        && opt.error_report.is_none()
        && opt.getdents_buf_bytes <= 128 * 1024
        && pin_cpu_count() == 0
    {
        if !root.exists() {
            return Err(anyhow!("root does not exist: {}", root.display()));
        }
        let (options, workers, sched) = prepare_scan(root, opt, 1);
        let direct = run_worker(
            0,
            &workers[0],
            &sched,
            &options,
            &AtomicU64::new(0),
            &crate::scanner::platform_scanner(),
            WorkerControl::default(),
        );
        return Ok(rollup::rollup_child_to_parent(direct));
    }
    let scanner = Arc::new(crate::scanner::platform_scanner());
    scan_directory_with(root, opt, scanner)
}

#[cfg(all(target_os = "linux", target_arch = "x86_64", not(target_env = "musl")))]
#[test]
fn single_worker_native_scan_matches_threaded_results_and_keeps_callbacks_off_caller() {
    let dir = tempfile::tempdir().unwrap();
    let sub = dir.path().join("child");
    std::fs::create_dir(&sub).unwrap();
    for n in 0..257 {
        std::fs::write(sub.join(format!("item-{n}")), b"payload").unwrap();
    }
    std::fs::hard_link(sub.join("item-0"), sub.join("alias")).unwrap();
    for size in [128 * 1024, 4096] {
        let opt = Options {
            threads: 1,
            getdents_buf_bytes: size,
            ..Default::default()
        };
        opt.dir_yield_every.store(17, Ordering::Relaxed);
        let native = scan_directory(dir.path(), &opt).unwrap();
        let threaded = scan_directory_with(
            dir.path(),
            &opt,
            Arc::new(crate::scanner::platform_scanner()),
        )
        .unwrap();
        assert_eq!(native.len(), 2);
        assert_eq!(native.len(), threaded.len());
        for (path, row) in native {
            let other = threaded[&path];
            assert_eq!(
                (row.files, row.logical, row.physical),
                (257, 257 * 7, other.physical)
            );
            assert_eq!((other.files, other.logical), (257, 257 * 7));
        }
    }
    let caller = std::thread::current().id();
    let off_thread = Arc::new(AtomicBool::new(false));
    let flag = off_thread.clone();
    let opt = Options {
        threads: 1,
        progress_every: 1,
        progress_callback: Some(Arc::new(move |_| {
            flag.store(std::thread::current().id() != caller, Ordering::Relaxed);
        })),
        ..Default::default()
    };
    scan_directory(dir.path(), &opt).unwrap();
    assert!(off_thread.load(Ordering::Relaxed));
}

/// Deliver a whole scan or completed child subtrees using the same native scanner.
///
/// Interactive scans prepare identity caches, depth, filesystem boundaries and counters
/// once for the original root. Hardlink attribution between children can differ from
/// a parallel batch scan, but the whole-root total follows the same policy. Direct root
/// files are an aggregate, not synthetic paths. Cancellation never emits `Finished`.
/// Fatal setup failures return `Err`; entry errors remain in `Options::error_count`.
pub fn scan_directory_mode(
    root: impl AsRef<Path>,
    opt: &Options,
    mode: ScanMode,
    mut emit: impl FnMut(ScanEvent),
) -> Result<()> {
    let root = root.as_ref();
    if opt.cancel.load(Ordering::Relaxed) {
        emit(ScanEvent::Cancelled);
        return Ok(());
    }
    if mode == ScanMode::Batch {
        let map = scan_directory(root, opt)?;
        if opt.cancel.load(Ordering::Relaxed) {
            emit(ScanEvent::Cancelled);
        } else {
            emit(ScanEvent::BatchCompleted { map });
            emit(if opt.cancel.load(Ordering::Relaxed) {
                ScanEvent::Cancelled
            } else {
                ScanEvent::Finished
            });
        }
        return Ok(());
    }
    if let Some(map) = try_scan_directory_via_mft(root, opt) {
        if opt.cancel.load(Ordering::Relaxed) {
            emit(ScanEvent::Cancelled);
        } else {
            emit(ScanEvent::BatchFallback {
                reason: BatchFallbackReason::Mft,
            });
            emit(ScanEvent::BatchCompleted { map });
            emit(if opt.cancel.load(Ordering::Relaxed) {
                ScanEvent::Cancelled
            } else {
                ScanEvent::Finished
            });
        }
        return Ok(());
    }
    if opt.cancel.load(Ordering::Relaxed) {
        emit(ScanEvent::Cancelled);
        return Ok(());
    }
    if !root.exists() {
        return Err(anyhow!("root does not exist: {}", root.display()));
    }
    let options = prepare_options(root, opt, effective_threads(opt));
    let mut pool = interactive::Pool::new(options.clone())?;
    let deferred = Arc::new(DeferredDirs(std::sync::Mutex::new(Vec::new())));
    let direct = pool.run(
        Job {
            dir: root.to_path_buf(),
            depth: 0,
            resume: None,
            unit: None,
            stat_batch: None,
        },
        Some(deferred.clone()),
    )?;
    if options.cancel.load(Ordering::Relaxed) {
        drop(pool);
        emit(ScanEvent::Cancelled);
        return Ok(());
    }
    let mut directories =
        std::mem::take(&mut *deferred.0.lock().unwrap_or_else(|e| e.into_inner()));
    directories.sort_unstable();
    directories.dedup();
    emit(ScanEvent::RootListed {
        root: root.to_path_buf(),
        directories: directories.clone(),
        direct_files: direct.get(root).copied().unwrap_or_default(),
    });
    for child in directories {
        if options.cancel.load(Ordering::Relaxed) {
            break;
        }
        let map = pool.run(
            Job {
                dir: child.clone(),
                depth: 1,
                resume: None,
                unit: None,
                stat_batch: None,
            },
            None,
        )?;
        if options.cancel.load(Ordering::Relaxed) {
            break;
        }
        emit(ScanEvent::ChildCompleted {
            root: child,
            map: rollup::rollup_child_to_parent(map),
        });
    }
    drop(pool);
    emit(if options.cancel.load(Ordering::Relaxed) {
        ScanEvent::Cancelled
    } else {
        ScanEvent::Finished
    });
    Ok(())
}

/// Prepare shared state for a scan: compiled options and a scheduler seeded with the root.
fn prepare_scan(
    root: &Path,
    opt: &Options,
    threads: usize,
) -> (Arc<Options>, Vec<Worker<Job>>, Arc<Scheduler>) {
    let options = prepare_options(root, opt, threads);
    let workers = Scheduler::make_workers(threads);
    let sched = Arc::new(Scheduler::new(&workers));
    sched.push_high(Job {
        dir: root.to_path_buf(),
        depth: 0,
        resume: None,
        unit: None,
        stat_batch: None,
    });
    (options, workers, sched)
}

fn prepare_options(root: &Path, opt: &Options, threads: usize) -> Arc<Options> {
    let mut compiled = opt.clone();
    compile_filters_in_place(&mut compiled);
    // Following links can revisit a directory forever (symlink or junction
    // pointing at an ancestor). Cycle detection is mandatory, not opt-in.
    if compiled.follow_links && compiled.visited_dirs.is_none() {
        compiled.visited_dirs = Some(Arc::new(DashMap::with_capacity(1024)));
    }
    // `count_hardlinks == false` means "count a hardlinked file once", which
    // needs the inode map. Leaving it unallocated made the dedupe silently do
    // nothing, so a tree with hardlinks reported more bytes than `du`.
    if !compiled.count_hardlinks && compiled.inode_cache.is_none() {
        // Unix checks the link count first. Most scans never insert a
        // single inode, so allocate each shard's buckets on first use.
        // Windows may need an identity for every file.
        #[cfg(unix)]
        let cache = DashMap::new();
        #[cfg(not(unix))]
        let cache = DashMap::with_capacity(1024);
        compiled.inode_cache = Some(Arc::new(cache));
    }
    #[cfg(windows)]
    if !compiled.count_hardlinks || compiled.one_file_system {
        compiled.root_fs_id = platform::filesystem_id(root);
    }
    #[cfg(windows)]
    {
        // Never inherit another scan's serial or invalidation state.
        compiled.windows_root_volume = if !follows_links(&compiled) {
            platform::local_root_volume_for_reuse(root)
                .map(|volume| Arc::new(AtomicU64::new(volume)))
        } else {
            None
        };
        compiled.windows_root_ntfs =
            compiled.windows_root_volume.is_some() && platform::is_ntfs(root);
    }
    #[cfg(not(windows))]
    if compiled.one_file_system {
        compiled.root_fs_id = platform::filesystem_id(root);
    }
    // Readahead is off unless asked for: it shortens latency by reading more
    // than the scan needs, which is the opposite of what a background scan
    // wants. Throughput opts in, an explicit setting always wins.
    compiled.io_prefetch = compiled
        .prefetch
        .unwrap_or(matches!(compiled.io_profile, IoProfile::Throughput));
    if compiled.io_profile == IoProfile::Gentle {
        // Gentle trades wall-clock for staying out of the way: few workers, and
        // no re-opening a large directory from a second worker.
        compiled.dir_yield_every.store(0, Ordering::Relaxed);
    }
    // Report the worker count that actually runs, not the one that was asked
    // for: the profile may have capped it.
    compiled.threads = threads;
    Arc::new(compiled)
}

/// Releases one job from the scheduler's in-flight count, including on unwind.
struct FinishOnDrop<'a>(&'a Scheduler);

impl Drop for FinishOnDrop<'_> {
    fn drop(&mut self) {
        self.0.finish_job();
    }
}

/// Worker loop shared by the thread-based and rayon-based schedulers.
fn run_worker(
    index: usize,
    local: &Worker<Job>,
    sched: &Scheduler,
    options: &Options,
    total_files: &AtomicU64,
    scanner: &dyn FileSystemScanner,
    control: WorkerControl<'_>,
) -> StatMap {
    #[cfg(any(feature = "prof-tracy", feature = "prof-puffin"))]
    profiling::register_thread!();
    let mut local_map: StatMap = HashMap::default();
    let mut next = index;
    let backoff = Backoff::new();
    loop {
        if options.cancel.load(Ordering::Relaxed)
            || control
                .abort
                .is_some_and(|flag| flag.load(Ordering::Relaxed))
            || sched.is_finished()
        {
            break;
        }
        let Some(Job {
            stat_batch,
            dir,
            depth,
            resume,
            unit,
        }) = sched.find_job(local, &mut next)
        else {
            if !sched.wait_for_work(&backoff) {
                break;
            }
            continue;
        };
        backoff.reset();
        #[cfg(any(feature = "prof-tracy", feature = "prof-puffin"))]
        profiling::scope!("process_dir_loop");
        let ctx = ScanContext {
            options,
            sched,
            local,
            total_files,
            deferred: control.deferred,
            unit: unit.as_ref(),
        };
        let dctx = DirContext {
            dir: &dir,
            depth,
            resume,
            batch: stat_batch.as_deref(),
        };
        // The counter must come back down even if process_dir unwinds, or the
        // remaining workers would wait for a job that will never finish.
        let done = FinishOnDrop(sched);
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            scanner.process_dir(&ctx, &dctx, &mut local_map);
        }));
        drop(done);
        // Children were counted into the unit before this, so it reaches zero
        // only once the whole subtree is through.
        if let (Some(unit), Some(counters)) = (&unit, &options.progress_counters) {
            unit.finish(counters);
        }
        if outcome.is_err() {
            // A failed interactive phase must never publish a partial map or
            // carry its pending work over to the next child.
            if let Some(abort) = control.abort {
                abort.store(true, Ordering::Relaxed);
            }
            // Release any queued jobs before this worker leaves.
            crate::error_handling::report_error(options, &dir, "scan worker panicked");
            while local.pop().is_some() {
                sched.finish_job();
            }
            break;
        }
    }
    local_map
}

fn merge_into(acc: &mut StatMap, mut part: StatMap) {
    if acc.is_empty() {
        *acc = part;
        return;
    }
    if part.len() > acc.capacity() {
        // When a later worker owns most directories, checking and inserting
        // the smaller table costs two lookups per earlier path. Avoid taking
        // over a sparsely populated table from a custom scanner.
        let earlier = acc.len();
        if earlier <= part.len() / 2
            && part.capacity() <= part.len().saturating_mul(2)
            && acc.keys().all(|path| {
                // Path equality ignores separators and some "." components.
                // Keep the first spelling seen by callers and reports.
                part.get_key_value(path)
                    .is_none_or(|(later, _)| path.as_os_str() == later.as_os_str())
            })
        {
            std::mem::swap(acc, &mut part);
        } else {
            // The union must contain at least part.len() keys. Reserving for
            // their sum can double the table even if every key overlaps.
            acc.reserve(part.len() - earlier);
        }
    }
    for (k, v) in part {
        acc.entry(k).or_default().add(&v);
    }
}

/// CPU count for thread pinning, or 0 when pinning is off.
///
/// Resolved once per process. `env::var` takes a global lock and walks the
/// environment, and this used to run on every worker as it started, which is
/// pure startup cost on a scan that never pins.
#[cfg(target_os = "linux")]
fn pin_cpu_count() -> i64 {
    use std::sync::OnceLock;
    static N: OnceLock<i64> = OnceLock::new();
    *N.get_or_init(|| {
        if std::env::var("HYPERDU_PIN_THREADS").ok().as_deref() != Some("1") {
            return 0;
        }
        unsafe { libc::sysconf(libc::_SC_NPROCESSORS_ONLN) }.max(0)
    })
}

#[cfg(target_os = "linux")]
fn pin_thread_if_requested(i: usize) {
    let ncpu = pin_cpu_count();
    if ncpu == 0 {
        return;
    }
    // Pin this worker to a CPU id based on index
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        let cpu = if ncpu > 0 {
            (i as i64 % ncpu) as usize
        } else {
            i
        };
        libc::CPU_ZERO(&mut set);
        libc::CPU_SET(cpu, &mut set);
        let _ = libc::sched_setaffinity(
            0,
            std::mem::size_of::<libc::cpu_set_t>(),
            &set as *const libc::cpu_set_t,
        );
    }
}

/// Variant of scan_directory that accepts a custom scanner implementation.
/// Useful for unit tests and alternative backends.
pub fn scan_directory_with(
    root: impl AsRef<Path>,
    opt: &Options,
    scanner: Arc<dyn FileSystemScanner>,
) -> Result<StatMap> {
    scan_direct_entries(root.as_ref(), opt, scanner).map(rollup::rollup_child_to_parent)
}

/// Return just the root row that [`scan_directory`] would report.
///
/// A missing row (for example after cancellation) is distinct from an empty
/// directory. The walk, link deduplication, progress and error reporting are
/// unchanged. Summing the native scanner's direct charges avoids resolving
/// and retaining every intermediate parent total.
pub fn scan_directory_total(root: impl AsRef<Path>, opt: &Options) -> Result<Option<Stat>> {
    let root = root.as_ref();
    // Preserve the MFT fallback and the synchronous one-worker path.
    if opt.use_mft || effective_threads(opt) == 1 {
        return scan_directory(root, opt).map(|map| map.get(root).copied());
    }
    if opt.cancel.load(Ordering::Relaxed) {
        return Ok(None);
    }
    let direct = scan_direct_entries(root, opt, Arc::new(crate::scanner::platform_scanner()))?;
    if !direct.contains_key(root) {
        return Ok(None);
    }
    let mut total = Stat::default();
    for row in direct.values() {
        total.add(row);
    }
    Ok(Some(total))
}

/// Keep the workers' direct charges for consumers which already aggregate
/// by directory identity. Public scan results always include descendants.
fn scan_direct_entries(
    root: &Path,
    opt: &Options,
    scanner: Arc<dyn FileSystemScanner>,
) -> Result<StatMap> {
    #[cfg(any(feature = "prof-tracy", feature = "prof-puffin"))]
    profiling::scope!("scan_directory");
    if !root.exists() {
        return Err(anyhow!("root does not exist: {}", root.display()));
    }

    let threads = effective_threads(opt);
    let total_files = Arc::new(AtomicU64::new(0));
    let (options, workers, sched) = prepare_scan(root, opt, threads);

    let mut handles = Vec::with_capacity(threads);
    for (i, local) in workers.into_iter().enumerate() {
        // The root is already pending. Every job publishes its children
        // before finishing, so zero is terminal for this one-shot scan.
        // Still join all workers already launched and merge their results.
        if sched.is_finished() || options.cancel.load(Ordering::Relaxed) {
            break;
        }
        let sched = sched.clone();
        let options = options.clone();
        let total_files = total_files.clone();
        let scanner = scanner.clone();
        let handle = std::thread::Builder::new()
            .name(format!("hyperdu-w{i}"))
            .spawn(move || {
                #[cfg(target_os = "linux")]
                pin_thread_if_requested(i);
                run_worker(
                    i,
                    &local,
                    &sched,
                    &options,
                    &total_files,
                    scanner.as_ref(),
                    WorkerControl::default(),
                )
            })
            .map_err(|e| anyhow!("failed to spawn worker thread: {e}"))?;
        handles.push(handle);
    }

    // Merge thread maps
    let mut merged: StatMap = HashMap::default();
    for h in handles {
        merge_into(&mut merged, h.join().unwrap_or_default());
    }

    Ok(merged)
}

/// Experimental rayon-based internal scheduler. Uses a rayon thread-pool with `opt.threads`
/// threads and runs worker loops as rayon tasks instead of OS threads.
#[cfg(feature = "rayon-inner")]
pub fn scan_directory_rayon(root: impl AsRef<Path>, opt: &Options) -> Result<StatMap> {
    use rayon::ThreadPoolBuilder;
    let scanner = Arc::new(crate::scanner::platform_scanner());
    let root = root.as_ref().to_path_buf();
    if !root.exists() {
        return Err(anyhow!("root does not exist: {}", root.display()));
    }
    let threads = effective_threads(opt);
    let total_files = Arc::new(AtomicU64::new(0));
    let (options, workers, sched) = prepare_scan(&root, opt, threads);
    let merged = Arc::new(std::sync::Mutex::new(HashMap::default()));
    let pool = ThreadPoolBuilder::new()
        .num_threads(threads)
        .build()
        .map_err(|e| anyhow!("failed to build rayon pool: {e}"))?;
    pool.install(|| {
        rayon::scope(|s| {
            for (i, local) in workers.into_iter().enumerate() {
                let sched = sched.clone();
                let options = options.clone();
                let total_files = total_files.clone();
                let merged = merged.clone();
                let scanner = scanner.clone();
                s.spawn(move |_| {
                    let part = run_worker(
                        i,
                        &local,
                        &sched,
                        &options,
                        &total_files,
                        scanner.as_ref(),
                        WorkerControl::default(),
                    );
                    let mut g = merged.lock().unwrap_or_else(|e| e.into_inner());
                    merge_into(&mut g, part);
                });
            }
        });
    });
    let merged = std::mem::take(&mut *merged.lock().unwrap_or_else(|e| e.into_inner()));
    Ok(rollup::rollup_child_to_parent(merged))
}

#[cfg(not(windows))]
#[inline(always)]
fn name_contains_patterns_bytes(name: &[u8], patterns: &[String]) -> bool {
    if patterns.is_empty() {
        return false;
    }
    for pat in patterns {
        let pb = pat.as_bytes();
        if pb.is_empty() {
            continue;
        }
        if memchr::memmem::find(name, pb).is_some() {
            return true;
        }
    }
    false
}

#[cfg(not(windows))]
#[inline(always)]
pub(crate) fn name_matches(name: &[u8], opt: &Options) -> bool {
    // The automaton is built from exactly `exclude_contains`, so a miss already
    // proves none of those patterns occur. Re-scanning with memmem afterwards
    // doubled the per-entry substring work for every name that is kept, which is
    // almost all of them.
    match &opt.exclude_ac {
        Some(ac) => {
            if ac.is_match(name) {
                return true;
            }
        }
        None => {
            if name_contains_patterns_bytes(name, &opt.exclude_contains) {
                return true;
            }
        }
    }
    if let Some(rs) = &opt.exclude_regex_set {
        if let Ok(s) = std::str::from_utf8(name) {
            if rs.is_match(s) {
                return true;
            }
        }
    }
    false
}

/// Name-level exclusion on UTF-16 names (Windows backends). No allocation.
#[cfg(windows)]
#[inline(always)]
pub(crate) fn wname_matches(name: &[u16], opt: &Options) -> bool {
    opt.exclude_contains_w.iter().any(|pat| {
        !pat.is_empty() && pat.len() <= name.len() && name.windows(pat.len()).any(|w| w == &pat[..])
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn worker_map(first: usize, count: usize, files: u64) -> StatMap {
        let mut map = StatMap::with_capacity(count);
        for i in first..first + count {
            map.insert(
                PathBuf::from(format!("root/dir-{i}")),
                Stat {
                    files,
                    logical: files * 3,
                    physical: files * 8,
                },
            );
        }
        map
    }

    #[test]
    fn skewed_merges_preserve_all_fields_in_both_orders() {
        for reverse in [false, true] {
            let mut parts = [worker_map(0, 8, 1), worker_map(4, 128, 2)];
            if reverse {
                parts.reverse();
            }
            let mut merged = StatMap::default();
            for part in parts {
                merge_into(&mut merged, part);
            }
            merge_into(&mut merged, StatMap::default());
            assert_eq!(merged.len(), 132);
            for i in 0..132 {
                let files = u64::from(i < 8) + 2 * u64::from(i >= 4);
                let s = merged[&PathBuf::from(format!("root/dir-{i}"))];
                assert_eq!(
                    (s.files, s.logical, s.physical),
                    (files, 3 * files, 8 * files)
                );
            }
        }
    }

    #[test]
    fn later_larger_maps_keep_the_first_spelling_of_equal_paths() {
        for first in ["root//dir-0", "root/./dir-0", "root/dir-0/"] {
            let mut merged = StatMap::default();
            merged.insert(PathBuf::from(first), Stat::default());
            for count in [64, 512] {
                merge_into(&mut merged, worker_map(0, count, 1));
            }
            let (path, stat) = merged.get_key_value(Path::new("root/dir-0")).unwrap();
            assert_eq!(path.as_os_str(), first);
            assert_eq!(stat.files, 2);
            assert_eq!(merged.len(), 512);
        }
    }

    #[test]
    fn overlapping_worker_maps_do_not_reserve_for_duplicate_keys() {
        // Leave one slot free so growth cannot be an implementation detail
        // of looking up a key in a completely full hash table.
        let count = StatMap::with_capacity(256).capacity() - 1;
        for earlier in [8, count] {
            let mut merged = worker_map(0, earlier, 1);
            let later = worker_map(0, count, 2);
            let limit = later.capacity();
            merge_into(&mut merged, later);
            assert_eq!(merged.len(), count);
            assert_eq!(merged.capacity(), limit);
            assert_eq!(merged[Path::new("root/dir-0")].files, 3);
        }

        let mut merged = worker_map(0, 8, 1);
        let mut sparse = worker_map(0, count, 2);
        sparse.reserve(count * 8);
        let oversized = sparse.capacity();
        merge_into(&mut merged, sparse);
        assert_eq!(merged.len(), count);
        assert!(merged.capacity() < oversized);
    }

    #[cfg(windows)]
    #[test]
    fn preparation_refreshes_volume_and_cache_for_each_scan() {
        let root = tempfile::tempdir().unwrap();
        let actual = platform::filesystem_id(root.path());
        assert_ne!(actual, 0);
        let stale = Arc::new(AtomicU64::new(u64::MAX));
        let opt = Options {
            root_fs_id: u64::MAX,
            windows_root_volume: Some(stale.clone()),
            ..Options::default()
        };
        for _ in 0..2 {
            let prepared = prepare_options(root.path(), &opt, 2);
            assert_eq!(prepared.root_fs_id, actual);
            assert!(prepared.inode_cache.is_some());
            if let Some(volume) = &prepared.windows_root_volume {
                assert!(!Arc::ptr_eq(volume, &stale));
                assert_eq!(volume.load(Ordering::Acquire), actual);
                volume.store(0, Ordering::Release);
            }
        }
        assert_eq!(stale.load(Ordering::Acquire), u64::MAX);
        let follow = prepare_options(
            root.path(),
            &Options {
                follow_links: true,
                ..opt
            },
            2,
        );
        assert!(follow.windows_root_volume.is_none());
        assert!(!follow.windows_root_ntfs);
        assert!(follow.visited_dirs.is_some());
    }

    #[cfg(unix)]
    #[test]
    fn inode_buckets_are_lazy_and_caller_supplied_maps_are_preserved() {
        let dir = tempfile::tempdir().unwrap();
        let opt = Options {
            count_hardlinks: false,
            ..Default::default()
        };
        let prepared = prepare_options(dir.path(), &opt, 1);
        let cache = prepared.inode_cache.as_ref().unwrap();
        assert_eq!(cache.capacity(), 0);
        assert!(!common_ops::hardlink_candidate(&prepared, 1));
        assert!(common_ops::hardlink_candidate(&prepared, 2));
        assert!(!common_ops::check_hardlink_duplicate(&prepared, 4, 17));
        assert!(common_ops::check_hardlink_duplicate(&prepared, 4, 17));
        assert!(!common_ops::check_hardlink_duplicate(&prepared, 5, 17));
        assert!(common_ops::hardlink_candidate(&prepared, 0));
        let reused = prepare_options(dir.path(), &prepared, 2);
        assert!(Arc::ptr_eq(cache, reused.inode_cache.as_ref().unwrap()));
        let fresh = prepare_options(dir.path(), &opt, 2);
        assert!(fresh.inode_cache.as_ref().unwrap().is_empty());
    }

    #[test]
    fn compile_filters_sets_needs_path_filter() {
        let mut opt = Options {
            exclude_contains: vec!["a".into()],
            ..Options::default()
        };
        compile_filters_in_place(&mut opt);
        assert!(!opt.needs_path_filter);

        opt.exclude_contains = vec!["a/b".into()];
        compile_filters_in_place(&mut opt);
        assert!(opt.needs_path_filter);

        opt.exclude_contains = vec![];
        opt.exclude_glob = vec!["**/x/**".into()];
        compile_filters_in_place(&mut opt);
        assert!(opt.needs_path_filter);

        opt.exclude_glob = vec![];
        opt.exclude_regex = vec![".*tmp$".into()];
        compile_filters_in_place(&mut opt);
        assert!(opt.needs_path_filter);
    }

    #[cfg(windows)]
    #[test]
    fn wname_matches_utf16_patterns() {
        let mut opt = Options {
            exclude_contains: vec!["node_modules".into(), "".into()],
            ..Options::default()
        };
        compile_filters_in_place(&mut opt);
        let hit: Vec<u16> = "my_node_modules_x".encode_utf16().collect();
        let miss: Vec<u16> = "node".encode_utf16().collect();
        assert!(wname_matches(&hit, &opt));
        assert!(!wname_matches(&miss, &opt));
    }
}
