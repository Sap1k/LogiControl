// SPDX-License-Identifier: GPL-3.0-or-later

//! Accounting for every thread this crate spawns, so tests can prove that
//! shutdown joins all of them, and the bounded stop of the reader threads.
//!
//! A reader thread (input monitor, steering feed) is stopped with a bound
//! ([`ThreadCounters::stop_worker`]): a read that hangs must not block a
//! control request or a detach. A thread that outlives its bound is kept as
//! an orphan and joined at shutdown ([`ThreadCounters::join_orphans`]), so
//! shutdown still joins every thread.

use logicontrol_common::{CancelToken, StopOutcome, Worker, lock};
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

/// Which kind of thread.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub enum ThreadKind {
    /// One per pipe, waiting for clients.
    Accept,
    /// One per open pipe connection.
    Connection,
    /// The event thread (runtime and coordinator events).
    Event,
    /// The control-plane input monitor's reader.
    InputMonitor,
    /// The soft-stop steering feed's reader.
    SteeringFeed,
    /// The thread running the ordered shutdown.
    Shutdown,
}

impl ThreadKind {
    /// Every kind, in declaration order (so `ALL[kind as usize] == kind`).
    pub const ALL: [ThreadKind; 6] = [
        Self::Accept,
        Self::Connection,
        Self::Event,
        Self::InputMonitor,
        Self::SteeringFeed,
        Self::Shutdown,
    ];

    /// The number of kinds.
    pub const COUNT: usize = Self::ALL.len();

    const fn index(self) -> usize {
        self as usize
    }
}

/// Threads spawned and exited per [`ThreadKind`], at one moment.
#[derive(Copy, Clone, Default, Eq, PartialEq)]
pub struct ThreadStats {
    spawned: [u64; ThreadKind::COUNT],
    exited: [u64; ThreadKind::COUNT],
}

impl ThreadStats {
    /// Threads of `kind` spawned so far (a failed spawn counts, and counts
    /// as exited).
    pub fn spawned(&self, kind: ThreadKind) -> u64 {
        self.spawned[kind.index()]
    }

    /// Threads of `kind` that have finished (normally or by panic).
    pub fn exited(&self, kind: ThreadKind) -> u64 {
        self.exited[kind.index()]
    }

    /// Threads spawned and not yet exited, the shutdown thread excluded
    /// (it may still be returning when the shutdown it ran is complete).
    pub fn live(&self) -> u64 {
        ThreadKind::ALL
            .into_iter()
            .filter(|kind| *kind != ThreadKind::Shutdown)
            .map(|kind| self.spawned(kind).saturating_sub(self.exited(kind)))
            .sum()
    }
}

impl fmt::Debug for ThreadStats {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut map = f.debug_map();
        for kind in ThreadKind::ALL {
            map.entry(
                &kind,
                &format_args!(
                    "{} spawned, {} exited",
                    self.spawned(kind),
                    self.exited(kind)
                ),
            );
        }
        map.finish()
    }
}

/// Spawned and exited counters per kind, and the reader threads that
/// outlived their stop.
#[derive(Debug, Default)]
pub(crate) struct ThreadCounters {
    spawned: [AtomicU64; ThreadKind::COUNT],
    exited: [AtomicU64; ThreadKind::COUNT],
    orphans: Mutex<Vec<(ThreadKind, JoinHandle<()>)>>,
}

struct ExitGuard<'a> {
    counter: &'a AtomicU64,
}

impl Drop for ExitGuard<'_> {
    fn drop(&mut self) {
        self.counter.fetch_add(1, Ordering::SeqCst);
    }
}

impl ThreadCounters {
    /// The counters now.
    pub fn stats(&self) -> ThreadStats {
        let load = |counters: &[AtomicU64; ThreadKind::COUNT]| {
            std::array::from_fn(|index| counters[index].load(Ordering::SeqCst))
        };
        ThreadStats {
            spawned: load(&self.spawned),
            exited: load(&self.exited),
        }
    }

    /// Spawns a named thread whose exit (normal or by panic) is counted.
    pub fn spawn<F>(
        self: &Arc<Self>,
        kind: ThreadKind,
        name: &str,
        body: F,
    ) -> std::io::Result<JoinHandle<()>>
    where
        F: FnOnce() + Send + 'static,
    {
        let counters = Arc::clone(self);
        self.spawned[kind.index()].fetch_add(1, Ordering::SeqCst);
        let result = std::thread::Builder::new()
            .name(name.to_owned())
            .spawn(move || {
                let _guard = ExitGuard {
                    counter: &counters.exited[kind.index()],
                };
                body();
            });
        if result.is_err() {
            // Never ran: count it as exited so live counts stay right.
            self.exited[kind.index()].fetch_add(1, Ordering::SeqCst);
        }
        result
    }

    /// A [`Worker`] on a counted thread (see [`Self::spawn`]).
    pub fn spawn_worker<F>(
        self: &Arc<Self>,
        kind: ThreadKind,
        name: &str,
        body: F,
    ) -> std::io::Result<Worker>
    where
        F: FnOnce(CancelToken) + Send + 'static,
    {
        Worker::spawn_with(|wrapped| self.spawn(kind, name, wrapped), body)
    }

    /// Stops a reader thread of `kind` within `grace`. Returns `false` when
    /// it did not finish in time; it is then kept and joined by
    /// [`Self::join_orphans`].
    pub fn stop_worker(&self, kind: ThreadKind, worker: Worker, grace: Duration) -> bool {
        match worker.stop(grace) {
            StopOutcome::Finished | StopOutcome::Panicked(_) => true,
            StopOutcome::Detached(thread) => {
                lock(&self.orphans).push((kind, thread));
                false
            }
        }
    }

    /// Joins every thread of `kind` that outlived its stop (shutdown).
    pub fn join_orphans(&self, kind: ThreadKind) {
        let orphans: Vec<JoinHandle<()>> = {
            let mut all = lock(&self.orphans);
            let (matching, others) = std::mem::take(&mut *all)
                .into_iter()
                .partition(|(orphan, _)| *orphan == kind);
            *all = others;
            matching.into_iter().map(|(_, thread)| thread).collect()
        };
        for orphan in orphans {
            let _ = orphan.join();
        }
    }
}

/// Stops `worker` and joins its thread without a bound: for threads whose
/// body returns promptly once cancelled (the accept and event threads).
pub(crate) fn join_worker(worker: Worker) {
    // `Duration::MAX` waits without a deadline, so the thread is always
    // joined (never `Detached`).
    let _ = worker.stop(Duration::MAX);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds_index_their_own_slot() {
        for (index, kind) in ThreadKind::ALL.into_iter().enumerate() {
            assert_eq!(kind.index(), index, "{kind:?}");
        }
    }

    #[test]
    fn workers_are_counted_and_orphans_joined_by_kind() {
        let counters = Arc::new(ThreadCounters::default());
        let worker = counters
            .spawn_worker(ThreadKind::Event, "test-event", |cancel| {
                cancel.wait_timeout(Duration::from_secs(30));
            })
            .unwrap();
        join_worker(worker);
        let (release, gate) = std::sync::mpsc::channel::<()>();
        let hung = counters
            .spawn_worker(ThreadKind::SteeringFeed, "test-hung", move |_| {
                let _ = gate.recv();
            })
            .unwrap();
        assert!(!counters.stop_worker(ThreadKind::SteeringFeed, hung, Duration::ZERO));
        counters.join_orphans(ThreadKind::InputMonitor);
        assert_eq!(counters.stats().live(), 1, "{:?}", counters.stats());
        drop(release);
        counters.join_orphans(ThreadKind::SteeringFeed);
        let stats = counters.stats();
        assert_eq!(stats.live(), 0, "{stats:?}");
        assert_eq!(stats.spawned(ThreadKind::Event), 1);
        assert_eq!(stats.exited(ThreadKind::SteeringFeed), 1);
    }
}
