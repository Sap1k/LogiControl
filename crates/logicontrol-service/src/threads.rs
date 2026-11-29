// SPDX-License-Identifier: GPL-3.0-or-later

//! Accounting for every thread this crate spawns, so tests can prove that
//! shutdown joins all of them.

use std::sync::atomic::{AtomicU64, Ordering};
use std::thread::JoinHandle;

/// Which kind of thread.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(crate) enum ThreadKind {
    Accept,
    Connection,
    Event,
    InputMonitor,
    SteeringFeed,
    Shutdown,
}

const KINDS: usize = 6;

impl ThreadKind {
    const fn index(self) -> usize {
        match self {
            Self::Accept => 0,
            Self::Connection => 1,
            Self::Event => 2,
            Self::InputMonitor => 3,
            Self::SteeringFeed => 4,
            Self::Shutdown => 5,
        }
    }
}

/// Spawned and exited counters per kind.
#[derive(Debug, Default)]
pub(crate) struct ThreadCounters {
    spawned: [AtomicU64; KINDS],
    exited: [AtomicU64; KINDS],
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
    pub fn spawned(&self, kind: ThreadKind) -> u64 {
        self.spawned[kind.index()].load(Ordering::SeqCst)
    }

    pub fn exited(&self, kind: ThreadKind) -> u64 {
        self.exited[kind.index()].load(Ordering::SeqCst)
    }

    /// Spawns a named thread whose exit (normal or by panic) is counted.
    pub fn spawn<F>(
        self: &std::sync::Arc<Self>,
        kind: ThreadKind,
        name: &str,
        body: F,
    ) -> std::io::Result<JoinHandle<()>>
    where
        F: FnOnce() + Send + 'static,
    {
        let counters = std::sync::Arc::clone(self);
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
}
