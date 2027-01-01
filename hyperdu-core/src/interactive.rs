//! One worker team per interactive scan. A phase is the root listing or a single
//! top-level subtree. Keep those phases serial so hardlink ownership, progress
//! and event ordering stay the same, while retaining thread-local I/O buffers.
use std::{
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{sync_channel, Receiver, RecvTimeoutError, SyncSender},
        Arc,
    },
    thread::{Builder, JoinHandle},
    time::Duration,
};

use anyhow::{anyhow, Result};

use crate::{
    merge_into, platform_scanner, run_worker, DeferredDirs, Job, Options, Scheduler, StatMap,
    WorkerControl,
};

struct Worker {
    start: SyncSender<Option<Arc<DeferredDirs>>>,
    done: Receiver<StatMap>,
    handle: JoinHandle<()>,
}

pub(super) struct Pool {
    workers: Vec<Worker>,
    scheduler: Arc<Scheduler>,
    abort: Arc<AtomicBool>,
}

// A panic outside process_dir (for example in the error reporter) can leave
// jobs outstanding. Stop peers even when the coordinator is waiting on another
// worker's reply. A normal exit also means the whole pool is shutting down.
struct AbortOnExit<'a>(&'a AtomicBool);

impl Drop for AbortOnExit<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

impl Pool {
    pub(super) fn new(options: Arc<Options>) -> Result<Self> {
        let queues = Scheduler::make_workers(options.threads);
        let mut pool = Self {
            workers: Vec::with_capacity(options.threads),
            scheduler: Arc::new(Scheduler::new(&queues)),
            abort: Arc::new(AtomicBool::new(false)),
        };
        let counter = Arc::new(AtomicU64::new(0));
        for (i, local) in queues.into_iter().enumerate() {
            let (start, commands) = sync_channel::<Option<Arc<DeferredDirs>>>(1);
            let (reply, done) = sync_channel(1);
            let sched = pool.scheduler.clone();
            let abort = pool.abort.clone();
            let opt = options.clone();
            let count = counter.clone();
            let handle = Builder::new()
                .name(format!("hyperdu-i{i}"))
                .spawn(move || {
                    let _stop_peers = AbortOnExit(&abort);
                    #[cfg(target_os = "linux")]
                    crate::pin_thread_if_requested(i);
                    let scanner = platform_scanner();
                    while let Ok(deferred) = commands.recv() {
                        let part = run_worker(
                            i,
                            &local,
                            &sched,
                            &opt,
                            &count,
                            &scanner,
                            WorkerControl {
                                deferred: deferred.as_deref(),
                                abort: Some(&abort),
                            },
                        );
                        if reply.send(part).is_err() {
                            break;
                        }
                    }
                })
                .map_err(|e| anyhow!("failed to spawn scan worker: {e}"))?;
            pool.workers.push(Worker {
                start,
                done,
                handle,
            });
        }
        Ok(pool)
    }

    pub(super) fn run(
        &mut self,
        start: Job,
        deferred: Option<Arc<DeferredDirs>>,
    ) -> Result<StatMap> {
        self.scheduler.push_high(start);
        let (lead, peers) = self.workers.split_first().expect("at least one worker");
        lead.start
            .send(deferred.clone())
            .map_err(|_| anyhow!("scan worker panicked"))?;
        // The root lists every child; use the full team immediately. Most
        // individual children finish in less time than waking a large pool.
        // Wait for a result, not a fixed sleep: a quick reply ends the phase.
        // Small pools need little coordination. Limit this shortcut to
        // Linux, where short receiver deadlines have been measured.
        if cfg!(target_os = "linux") && deferred.is_none() && self.workers.len() >= 4 {
            match lead.done.recv_timeout(Duration::from_micros(50)) {
                Ok(part) => return self.completed(part),
                Err(RecvTimeoutError::Disconnected) => return Err(anyhow!("scan worker panicked")),
                Err(RecvTimeoutError::Timeout) => {}
            }
        }
        for worker in peers {
            worker
                .start
                .send(deferred.clone())
                .map_err(|_| anyhow!("scan worker panicked"))?;
        }
        // A reply racing the timeout still belongs to this phase. Drain one
        // reply from every started worker before seeding another phase.
        let mut merged = StatMap::default();
        for worker in &self.workers {
            let part = worker
                .done
                .recv()
                .map_err(|_| anyhow!("scan worker panicked"))?;
            merge_into(&mut merged, part);
        }
        self.completed(merged)
    }

    fn completed(&self, merged: StatMap) -> Result<StatMap> {
        if self.abort.load(Ordering::Relaxed) {
            return Err(anyhow!("scan worker panicked"));
        }
        Ok(merged)
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        // Also handles partial startup, cancellation, and unwinding emit().
        // Each worker has at most one outstanding reply and a one-slot channel,
        // so none needs a receiver to drain its result during shutdown.
        self.abort.store(true, Ordering::Relaxed);
        for worker in self.workers.drain(..) {
            drop(worker.start);
            let _ = worker.handle.join();
        }
    }
}
