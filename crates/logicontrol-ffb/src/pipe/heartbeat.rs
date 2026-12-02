// SPDX-License-Identifier: GPL-3.0-or-later

//! The heartbeat thread of one bound session.

use super::HEARTBEAT_THREAD_NAME;
use super::channel::{ChannelState, Failure, Shared};
use crate::guard;
use logicontrol_common::{CancelToken, Clock, Micros, StopOutcome, Worker, lock};
use logicontrol_protocol::ipc::provider::ProviderRequest;
use std::sync::Arc;
use std::time::Duration;

/// Shortest heartbeat wait, so a clock that does not move cannot spin the thread.
const HEARTBEAT_MIN_WAIT: Duration = Duration::from_millis(1);
/// The heartbeat thread only waits and sends empty frames.
const HEARTBEAT_STACK_BYTES: usize = 64 * 1024;

/// The heartbeat thread ([`HEARTBEAT_THREAD_NAME`]). Dropping it stops it as
/// [`Self::stop`] does.
pub(super) struct Heartbeat {
    /// `None` once stopped.
    worker: Option<Worker>,
    /// How long [`Self::stop`] waits for the body to finish: one request
    /// deadline (the thread may be inside a heartbeat) plus the same again
    /// for cancelling the request and scheduling.
    stop_wait: Duration,
}

impl Heartbeat {
    /// Starts the thread. On error nothing was started.
    pub(super) fn start(
        shared: Arc<Shared>,
        clock: Arc<dyn Clock>,
        interval: Duration,
    ) -> std::io::Result<Self> {
        let stop_wait = shared.deadline.saturating_mul(2);
        let worker = Worker::spawn_with(
            |body| {
                std::thread::Builder::new()
                    .name(HEARTBEAT_THREAD_NAME.to_owned())
                    .stack_size(HEARTBEAT_STACK_BYTES)
                    .spawn(body)
            },
            // Everything this closure owns (`shared`, `clock`, `cancel`) is
            // dropped when it returns, before `Worker` reports the body as
            // finished.
            move |cancel| {
                // No panic may unwind out of a thread of an in-process COM
                // server; a panicking heartbeat drops the connection instead
                // of leaving it open unattended.
                let finished = guard::value(false, || {
                    heartbeat_loop(&shared, &*clock, interval, &cancel);
                    true
                });
                if !finished {
                    shared.disconnect_locked(&mut lock(&shared.channel), ChannelState::Closed);
                }
            },
        )?;
        Ok(Self {
            worker: Some(worker),
            stop_wait,
        })
    }

    /// Stops the thread and joins it. Returns `false` if the thread did not
    /// finish within `stop_wait`; it is then detached and the shared
    /// connection must not be locked again.
    ///
    /// Why not a bare `join`: when a process exits, Windows terminates every
    /// other thread before running `DLL_PROCESS_DETACH`, so a heartbeat thread
    /// can be gone without having run its epilogue, possibly while holding
    /// the channel mutex. If something then releases the driver during
    /// teardown, a bare `JoinHandle::join` would return (the thread handle is
    /// signalled) but std would panic because the thread never stored its
    /// result, and locking the channel afterwards could hang forever.
    /// [`Worker::stop`] waits for the "body finished" signal first, with a
    /// bound, which keeps both paths finite. In normal operation (final
    /// `Release` on a game thread, not under the loader lock) the signal
    /// arrives within one request deadline and the join that follows returns
    /// as soon as the thread has exited.
    pub(super) fn stop(&mut self) -> bool {
        let Some(worker) = self.worker.take() else {
            return true;
        };
        match worker.stop(self.stop_wait) {
            // The body is guarded, so it does not panic; either way the
            // thread has been joined.
            StopOutcome::Finished | StopOutcome::Panicked(_) => true,
            StopOutcome::Detached(thread) => {
                // Terminated by process exit, or stuck far beyond its request
                // deadline. Detach rather than hang.
                drop(thread);
                false
            }
        }
    }
}

impl Drop for Heartbeat {
    fn drop(&mut self) {
        self.stop();
    }
}

/// The heartbeat thread's body. Returns when cancelled or when the
/// connection is gone.
fn heartbeat_loop(shared: &Shared, clock: &dyn Clock, interval: Duration, cancel: &CancelToken) {
    let interval_micros = Micros::from_duration(interval);
    loop {
        let wait = {
            let channel = lock(&shared.channel);
            if channel.connection.is_none() {
                return;
            }
            let idle = clock.now().saturating_since(channel.last_request);
            interval
                .saturating_sub(idle.to_duration())
                .max(HEARTBEAT_MIN_WAIT)
        };
        if cancel.wait_timeout(wait) {
            return;
        }
        let mut channel = lock(&shared.channel);
        if channel.connection.is_none() {
            return;
        }
        // Every valid request renews the broker's lease: skip the heartbeat
        // when the calling thread sent something recently.
        if clock.now().saturating_since(channel.last_request) < interval_micros {
            continue;
        }
        match shared.exchange_locked(
            &mut channel,
            clock,
            ProviderRequest::Heartbeat.opcode(),
            &[],
        ) {
            Ok(_) => {}
            Err(Failure::Refused(_)) => {
                // A refused heartbeat means the broker no longer accepts this
                // session; treat it like a lost connection.
                shared.disconnect_locked(&mut channel, ChannelState::Closed);
                return;
            }
            Err(Failure::Lost(_) | Failure::Incompatible) => return,
        }
    }
}
