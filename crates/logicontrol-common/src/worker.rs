// SPDX-License-Identifier: GPL-3.0-or-later

//! [`Worker`]: the owner of one named background thread with cooperative
//! cancellation and a bounded stop.

use std::fmt;
use std::sync::Mutex;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::JoinHandle;
use std::time::Duration;

use crate::{CancelToken, lock, panic_text};

/// The thread body as handed to a custom spawn function: the caller's body
/// wrapped so that the worker learns when it has finished.
pub type WorkerBody = Box<dyn FnOnce() + Send + 'static>;

/// Owns one background thread.
///
/// The body receives a [`CancelToken`] and is expected to return soon after
/// it is cancelled. [`Worker::stop`] cancels and waits a bounded time; it
/// never blocks without a bound and never leaks the thread silently: a thread
/// still running after the grace period is handed back as
/// [`StopOutcome::Detached`]. Dropping a `Worker` cancels it without waiting.
pub struct Worker {
    cancel: CancelToken,
    /// Disconnected when the body has returned or unwound. Behind a mutex so
    /// that a `Worker` is `Sync` and can sit in shared state.
    done: Mutex<Receiver<()>>,
    /// `None` only after [`Worker::stop`] has taken it.
    thread: Option<JoinHandle<()>>,
}

/// How [`Worker::stop`] ended.
#[must_use = "a detached thread must be kept or reported"]
pub enum StopOutcome {
    /// The body returned and the thread was joined.
    Finished,
    /// The body panicked; the thread was joined. Holds the panic text.
    Panicked(String),
    /// The body was still running when the grace period ran out. The thread
    /// is cancelled but not joined; the caller decides whether to keep the
    /// handle (and join it later) or let it go.
    Detached(JoinHandle<()>),
}

impl fmt::Debug for StopOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Finished => f.write_str("Finished"),
            Self::Panicked(text) => f.debug_tuple("Panicked").field(text).finish(),
            Self::Detached(_) => f.write_str("Detached"),
        }
    }
}

impl Worker {
    /// Spawns `body` on a new thread named `name`.
    ///
    /// # Errors
    ///
    /// The error of [`std::thread::Builder::spawn`]; nothing was started.
    pub fn spawn<F>(name: &str, body: F) -> std::io::Result<Self>
    where
        F: FnOnce(CancelToken) + Send + 'static,
    {
        Self::spawn_with(
            |wrapped| {
                std::thread::Builder::new()
                    .name(name.to_owned())
                    .spawn(wrapped)
            },
            body,
        )
    }

    /// Spawns `body` through `spawn`, which must start exactly one thread
    /// running the [`WorkerBody`] it is given and return that thread's
    /// handle. Use this to set a stack size or to count threads.
    ///
    /// # Errors
    ///
    /// Whatever `spawn` returns; nothing was started.
    pub fn spawn_with<S, F>(spawn: S, body: F) -> std::io::Result<Self>
    where
        S: FnOnce(WorkerBody) -> std::io::Result<JoinHandle<()>>,
        F: FnOnce(CancelToken) + Send + 'static,
    {
        let cancel = CancelToken::new();
        let token = cancel.clone();
        let (done_signal, done) = mpsc::channel::<()>();
        let thread = spawn(Box::new(move || {
            // Dropped when the body returns or unwinds, which disconnects
            // `done`; declared first so that it drops last.
            let _done: Sender<()> = done_signal;
            body(token);
        }))?;
        Ok(Self {
            cancel,
            done: Mutex::new(done),
            thread: Some(thread),
        })
    }

    /// Asks the body to return. Idempotent; does not wait.
    pub fn cancel(&self) {
        self.cancel.cancel();
    }

    /// Whether the body has returned or unwound. Does not wait.
    pub fn is_finished(&self) -> bool {
        matches!(
            lock(&self.done).try_recv(),
            Err(mpsc::TryRecvError::Disconnected)
        )
    }

    /// Cancels the body, waits at most `grace` for it to finish, then joins
    /// the thread. Never waits longer than `grace` plus the thread's own
    /// exit after its body has returned.
    pub fn stop(mut self, grace: Duration) -> StopOutcome {
        self.cancel.cancel();
        let Some(thread) = self.thread.take() else {
            return StopOutcome::Finished;
        };
        let finished = lock(&self.done).recv_timeout(grace);
        match finished {
            Ok(()) | Err(RecvTimeoutError::Disconnected) => match thread.join() {
                Ok(()) => StopOutcome::Finished,
                Err(payload) => StopOutcome::Panicked(panic_text(&*payload)),
            },
            Err(RecvTimeoutError::Timeout) => StopOutcome::Detached(thread),
        }
    }
}

impl Drop for Worker {
    /// Cancels without waiting. A worker that should be joined is stopped
    /// with [`Worker::stop`] instead.
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

impl fmt::Debug for Worker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Worker")
            .field("cancelled", &self.cancel.is_cancelled())
            .field(
                "thread",
                &self.thread.as_ref().and_then(|t| t.thread().name()),
            )
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Long enough never to run out on a loaded machine; only a bound.
    const GENEROUS: Duration = Duration::from_secs(30);

    #[test]
    fn a_worker_can_be_shared_between_threads() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<Worker>();
    }

    #[test]
    fn stop_joins_a_body_that_honours_cancellation() {
        let worker = Worker::spawn("test-finish", |cancel| {
            cancel.wait_timeout(GENEROUS);
        })
        .unwrap();
        assert!(matches!(worker.stop(GENEROUS), StopOutcome::Finished));
    }

    #[test]
    fn stop_reports_a_panic_with_its_text() {
        let (started, entered) = mpsc::channel();
        let worker = Worker::spawn("test-panic", move |_| {
            let _ = started.send(());
            panic!("boom {}", 7);
        })
        .unwrap();
        entered.recv().unwrap();
        match worker.stop(GENEROUS) {
            StopOutcome::Panicked(text) => assert_eq!(text, "boom 7"),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn stop_detaches_a_body_that_outlives_the_grace_period() {
        let (release, gate) = mpsc::channel::<()>();
        let (seen_tx, seen_cancel) = mpsc::channel();
        let worker = Worker::spawn("test-detach", move |cancel| {
            // Ignores cancellation until the test opens the gate.
            let _ = gate.recv();
            let _ = seen_tx.send(cancel.is_cancelled());
        })
        .unwrap();
        let StopOutcome::Detached(thread) = worker.stop(Duration::from_millis(20)) else {
            panic!("expected a detached thread");
        };
        drop(release);
        assert!(seen_cancel.recv().unwrap(), "stop cancels before waiting");
        thread.join().unwrap();
    }

    #[test]
    fn drop_cancels_without_joining() {
        let (seen_tx, seen_cancel) = mpsc::channel();
        let worker = Worker::spawn("test-drop", move |cancel| {
            let _ = seen_tx.send(cancel.wait_timeout(GENEROUS));
        })
        .unwrap();
        drop(worker);
        assert!(seen_cancel.recv().unwrap());
    }

    #[test]
    fn cancel_wakes_the_body_without_stopping_the_worker() {
        let (seen_tx, seen_cancel) = mpsc::channel();
        let worker = Worker::spawn("test-cancel", move |cancel| {
            let _ = seen_tx.send(cancel.wait_timeout(GENEROUS));
        })
        .unwrap();
        worker.cancel();
        assert!(seen_cancel.recv().unwrap());
        assert!(matches!(worker.stop(GENEROUS), StopOutcome::Finished));
    }

    #[test]
    fn is_finished_is_false_while_the_body_runs() {
        let (release, gate) = mpsc::channel::<()>();
        let worker = Worker::spawn("test-finished", move |_| {
            let _ = gate.recv();
        })
        .unwrap();
        assert!(!worker.is_finished());
        drop(release);
        assert!(matches!(worker.stop(GENEROUS), StopOutcome::Finished));
    }

    #[test]
    fn spawn_with_uses_the_given_spawn_function() {
        let mut calls = 0;
        let worker = Worker::spawn_with(
            |body| {
                calls += 1;
                std::thread::Builder::new()
                    .name("test-custom".to_owned())
                    .stack_size(64 * 1024)
                    .spawn(body)
            },
            |_| {},
        )
        .unwrap();
        assert!(matches!(worker.stop(GENEROUS), StopOutcome::Finished));
        assert_eq!(calls, 1);
    }

    #[test]
    fn spawn_with_passes_on_a_spawn_error() {
        let result = Worker::spawn_with(|_body| Err(std::io::Error::other("refused")), |_| {});
        assert!(result.is_err());
    }
}
