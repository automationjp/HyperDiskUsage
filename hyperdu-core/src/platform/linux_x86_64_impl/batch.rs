//! Spreading the `statx` calls of one huge directory over every worker.
//!
//! A directory is read by one thread, and with the sizes coming from a
//! per-file `statx` that thread is the whole scan when the directory is flat:
//! 200,000 files took 346 ms at one thread and 360 ms at sixteen. Once a
//! directory has shown itself to be large, its remaining regular files are cut
//! into batches that any idle worker takes. Small directories never get here.
use std::{
    ffi::CStr,
    sync::{atomic::Ordering, Arc},
};

use crate::{
    scheduler::{BatchFd, StatBatch},
    DirContext, ScanContext, Stat, StatMap,
};

/// Entries read from a directory before it counts as large.
pub(super) const LARGE_AFTER: usize = 4096;
/// Files per batch: about a millisecond of `statx`, long enough to amortize the
/// hand-off and short enough to spread over every worker.
const BATCH_FILES: usize = 1024;
// d_reclen is u16 and includes a fixed header. Even the longest single
// dirent name including its NUL fits, regardless of filesystem NAME_MAX.
const NAME_BYTES: usize = 64 * 1024;

/// Names collected for the next batch of one directory.
pub(super) struct Pending {
    names: Vec<u8>,
    count: usize,
    fd: Option<Arc<BatchFd>>,
}

impl Pending {
    pub fn new() -> Self {
        Self {
            names: Vec::new(),
            count: 0,
            fd: None,
        }
    }

    /// Queue `name`; cuts a batch when it is full.
    pub fn push(
        &mut self,
        ctx: &ScanContext,
        dctx: &DirContext,
        fd: libc::c_int,
        stat_cur: &mut Stat,
        name: &[u8],
    ) {
        if self.names.len() + name.len() + 1 > NAME_BYTES {
            self.flush(ctx, dctx, fd, stat_cur);
            if ctx.options.cancel.load(Ordering::Relaxed) {
                return;
            }
        }
        self.names.extend_from_slice(name);
        self.names.push(0);
        self.count += 1;
        if self.count >= BATCH_FILES {
            self.flush(ctx, dctx, fd, stat_cur);
        }
    }

    pub fn flush(
        &mut self,
        ctx: &ScanContext,
        dctx: &DirContext,
        fd: libc::c_int,
        stat_cur: &mut Stat,
    ) {
        if self.count == 0 || ctx.options.cancel.load(Ordering::Relaxed) {
            return;
        }
        if !ctx.sched.can_share_batch() {
            self.run_inline(ctx, dctx, fd, stat_cur);
            return;
        }
        let shared = match &self.fd {
            Some(shared) => shared.clone(),
            None => {
                // SAFETY: `fd` is the caller's open directory descriptor.
                let dup = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
                if dup < 0 {
                    // Out of descriptors: the batch cannot leave this thread, but
                    // the caller's descriptor is still open, so stat it in place.
                    self.run_inline(ctx, dctx, fd, stat_cur);
                    return;
                }
                let shared = Arc::new(BatchFd(dup));
                self.fd = Some(shared.clone());
                shared
            }
        };
        let batch = self.take(shared);
        ctx.enqueue_stat_batch(dctx.dir.to_path_buf(), dctx.depth, batch);
    }

    fn run_inline(
        &mut self,
        ctx: &ScanContext,
        dctx: &DirContext,
        fd: libc::c_int,
        stat_cur: &mut Stat,
    ) {
        // No descriptor duplication, progress unit or queue allocation. Keep
        // the producer's buffer to reuse it while consumers are busy.
        run(ctx, dctx, fd, &self.names, self.count, stat_cur);
        self.names.clear();
        self.count = 0;
    }

    fn take(&mut self, fd: Arc<BatchFd>) -> StatBatch {
        let count = std::mem::take(&mut self.count);
        StatBatch {
            fd,
            names: std::mem::take(&mut self.names),
            count,
        }
    }
}

/// Run a batch another worker took from the queue.
pub(super) fn process_batch(
    ctx: &ScanContext,
    dctx: &DirContext,
    batch: &StatBatch,
    map: &mut StatMap,
) {
    let stat_cur = map.entry(dctx.dir.to_path_buf()).or_default();
    run(ctx, dctx, batch.fd.0, &batch.names, batch.count, stat_cur);
}

fn run(
    ctx: &ScanContext,
    dctx: &DirContext,
    fd: libc::c_int,
    names: &[u8],
    count: usize,
    stat_cur: &mut Stat,
) {
    let opt = ctx.options;
    let dir = dctx.dir;
    let mut query = super::strict::Query::new(opt);
    let mut counted = crate::platform::linux_helpers::FileCounter::new(opt);
    let mut remaining = names;
    for _ in 0..count {
        if opt.cancel.load(Ordering::Relaxed) {
            break;
        }
        // Pending stores one trailing NUL per name. Find the boundary and
        // obtain the C string in a single pass, with no second validation.
        let Ok(name) = CStr::from_bytes_until_nul(remaining) else {
            break;
        };
        remaining = &remaining[name.to_bytes_with_nul().len()..];
        super::account_entry(ctx, dctx, fd, &mut query, name, stat_cur, &mut counted);
    }
    counted.flush(ctx, opt, dir);
}

#[cfg(test)]
mod tests {
    use std::{fs, os::fd::AsRawFd, sync::atomic::AtomicU64};

    use super::*;
    use crate::{scheduler::Scheduler, CompatMode, IoProfile, Options};

    // Drive the producer without consumers so a regression that silently
    // disables batching cannot pass merely because the totals still match.
    #[test]
    fn only_parallel_non_gentle_scans_defer_regular_files() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..=LARGE_AFTER {
            fs::File::create(dir.path().join(i.to_string())).unwrap();
        }
        for (profile, threads, expected) in [
            (IoProfile::Gentle, 2, 0),
            (IoProfile::Balanced, 1, 0),
            (IoProfile::Balanced, 2, 1),
            (IoProfile::Throughput, 2, 1),
        ] {
            let options = Options {
                threads,
                io_profile: profile,
                ..Options::default()
            };
            options.dir_yield_every.store(0, Ordering::Relaxed);
            let workers = Scheduler::make_workers(threads);
            let sched = Scheduler::new(&workers);
            let ctx = ScanContext {
                options: &options,
                sched: &sched,
                local: &workers[0],
                total_files: &AtomicU64::new(0),
                deferred: None,
                unit: None,
            };
            let dctx = DirContext {
                dir: dir.path(),
                depth: 0,
                resume: None,
                batch: None,
            };
            let mut map = StatMap::default();
            super::super::process_dir(&ctx, &dctx, &mut map);
            assert_eq!(workers[0].len(), expected, "{profile:?} {threads}");
            if let Some(job) = workers[0].pop() {
                let batch = job.stat_batch.unwrap();
                assert_eq!(batch.count, 1);
                process_batch(&ctx, &dctx, &batch, &mut map);
                sched.finish_job();
            }
            assert_eq!(map[dir.path()].files, LARGE_AFTER as u64 + 1);
            assert!(sched.is_finished());
        }
    }

    #[test]
    fn batch_observes_directory_replacement_depth_and_cancellation() {
        let dir = tempfile::tempdir().unwrap();
        let fd = fs::File::open(dir.path()).unwrap();
        fs::create_dir(dir.path().join("moved")).unwrap();
        fs::write(dir.path().join("data"), b"abc").unwrap();
        let batch = StatBatch {
            fd: Arc::new(BatchFd(std::os::fd::IntoRawFd::into_raw_fd(
                fd.try_clone().unwrap(),
            ))),
            names: b"moved\0data\0".to_vec(),
            count: 2,
        };
        for compat_mode in [CompatMode::GnuStrict, CompatMode::HyperDU] {
            for (depth, cancelled, expect_dir) in
                [(0, false, true), (1, false, false), (0, true, false)]
            {
                let options = Options {
                    compat_mode,
                    prune_depth: 1,
                    ..Options::default()
                };
                options.cancel.store(cancelled, Ordering::Relaxed);
                let workers = Scheduler::make_workers(2);
                let sched = Scheduler::new(&workers);
                let ctx = ScanContext {
                    options: &options,
                    sched: &sched,
                    local: &workers[0],
                    total_files: &AtomicU64::new(0),
                    deferred: None,
                    unit: None,
                };
                let dctx = DirContext {
                    dir: dir.path(),
                    depth,
                    resume: None,
                    batch: Some(&batch),
                };
                let mut stat = Stat::default();
                run(
                    &ctx,
                    &dctx,
                    fd.as_raw_fd(),
                    &batch.names,
                    batch.count,
                    &mut stat,
                );
                assert_eq!(stat.files, u64::from(!cancelled));
                assert_eq!(stat.logical, if cancelled { 0 } else { 3 });
                let job = workers[0].pop();
                assert_eq!(job.is_some(), expect_dir);
                if let Some(job) = job {
                    assert_eq!(job.dir, dir.path().join("moved"));
                    assert_eq!(job.depth, 1);
                    sched.finish_job();
                }
                assert!(sched.is_finished());
            }
        }
    }

    #[test]
    fn a_missing_batched_file_marks_the_scan_incomplete_but_keeps_other_files() {
        let dir = tempfile::tempdir().unwrap();
        let fd = fs::File::open(dir.path()).unwrap();
        fs::write(dir.path().join("data"), b"abc").unwrap();
        fs::write(dir.path().join("other"), b"abcd").unwrap();
        for compat_mode in [CompatMode::HyperDU, CompatMode::GnuStrict] {
            let options = Options {
                compat_mode,
                ..Options::default()
            };
            let workers = Scheduler::make_workers(2);
            let sched = Scheduler::new(&workers);
            let ctx = ScanContext {
                options: &options,
                sched: &sched,
                local: &workers[0],
                total_files: &AtomicU64::new(0),
                deferred: None,
                unit: None,
            };
            let dctx = DirContext {
                dir: dir.path(),
                depth: 0,
                resume: None,
                batch: None,
            };
            let mut stat = Stat::default();
            run(
                &ctx,
                &dctx,
                fd.as_raw_fd(),
                b"data\0gone\0other\0",
                3,
                &mut stat,
            );
            assert_eq!((stat.files, stat.logical), (2, 7));
            assert_eq!(options.error_count.load(Ordering::Relaxed), 1);
        }
    }

    #[test]
    fn bounded_queue_executes_excess_names_inline_and_resumes_sharing() {
        let dir = tempfile::tempdir().unwrap();
        let fd = fs::File::open(dir.path()).unwrap();
        let name = "x".repeat(255);
        fs::write(dir.path().join(&name), b"abc").unwrap();
        let options = Options {
            threads: 2,
            progress_every: 1,
            ..Options::default()
        };
        let workers = Scheduler::make_workers(2);
        let sched = Scheduler::new(&workers);
        let files = AtomicU64::new(0);
        let ctx = ScanContext {
            options: &options,
            sched: &sched,
            local: &workers[0],
            total_files: &files,
            deferred: None,
            unit: None,
        };
        let dctx = DirContext {
            dir: dir.path(),
            depth: 0,
            resume: None,
            batch: None,
        };
        let mut pending = Pending::new();
        let mut stat = Stat::default();
        let per_batch = NAME_BYTES / (name.len() + 1);
        // No consumers: four batches fill this scheduler, a fifth is synchronous.
        for _ in 0..5 * per_batch {
            pending.push(&ctx, &dctx, fd.as_raw_fd(), &mut stat, name.as_bytes());
        }
        pending.flush(&ctx, &dctx, fd.as_raw_fd(), &mut stat);
        assert_eq!(workers[0].len(), 4);
        assert_eq!(stat.files, per_batch as u64);
        assert!(pending.names.is_empty());
        let mut map = StatMap::default();
        let consume = || {
            let job = workers[0].pop().unwrap();
            let batch = job.stat_batch.unwrap();
            assert!(batch.names.len() <= NAME_BYTES);
            sched.finish_job();
            batch
        };
        process_batch(&ctx, &dctx, &consume(), &mut map);
        pending.push(&ctx, &dctx, fd.as_raw_fd(), &mut stat, name.as_bytes());
        pending.flush(&ctx, &dctx, fd.as_raw_fd(), &mut stat);
        assert_eq!(workers[0].len(), 4);
        for _ in 0..4 {
            process_batch(&ctx, &dctx, &consume(), &mut map);
        }
        stat.add(&map[dir.path()]);
        assert_eq!(stat.files, (5 * per_batch + 1) as u64);
        assert_eq!(stat.logical, stat.files * 3);
        assert_eq!(files.load(Ordering::Relaxed), stat.files);
        assert!(sched.is_finished());
    }
}
