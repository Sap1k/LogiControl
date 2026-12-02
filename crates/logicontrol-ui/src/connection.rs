// SPDX-License-Identifier: GPL-3.0-or-later

//! The real broker connection: [`ApiFactory`]s over [`PipeControlClient`].
//!
//! Connection handling lives in the client, not in the reducer: a client
//! starts disconnected and connects lazily on its first request; after a
//! transport failure the next request makes exactly one connect attempt
//! (no retry loops). `ClientError`s reach the state model unchanged, so
//! `VersionMismatch` and `ServerNotOwnedByUser` become their own connection
//! states there.
//!
//! The safety worker gets its own client with
//! [`SHORT_REQUEST_DEADLINE`], so Emergency Stop and force-test renewals never
//! wait behind a slow request on the main connection.

use logicontrol_client::{ClientResult, PipeControlClient, SHORT_REQUEST_DEADLINE};
use logicontrol_ipc::InstanceName;

use crate::worker::ApiFactory;

/// A not yet connected client for the main request worker (default 5 s
/// deadline) on the pipes of `instance` (`None` = production). Fails only
/// when the pipe name cannot be built (the current user's SID is
/// unavailable).
pub fn main_client(instance: Option<&InstanceName>) -> ClientResult<PipeControlClient> {
    PipeControlClient::disconnected(instance)
}

/// A not yet connected client for the safety worker
/// ([`SHORT_REQUEST_DEADLINE`]). Fails like [`main_client`].
pub fn safety_client(instance: Option<&InstanceName>) -> ClientResult<PipeControlClient> {
    let mut client = PipeControlClient::disconnected(instance)?;
    client.set_request_deadline(SHORT_REQUEST_DEADLINE);
    Ok(client)
}

/// The two factories for [`crate::app::Backend::Threaded`]: the main and the
/// safety client, created here (no connection is made) and handed to their
/// worker threads, where each connects on its first request. Fails like
/// [`main_client`].
pub fn pipe_factories(instance: Option<&InstanceName>) -> ClientResult<(ApiFactory, ApiFactory)> {
    let main = main_client(instance)?;
    let safety = safety_client(instance)?;
    Ok((
        Box::new(move || Box::new(main)),
        Box::new(move || Box::new(safety)),
    ))
}
