// SPDX-License-Identifier: GPL-3.0-or-later

//! The connection of one bound session, shared by the calling thread and
//! the heartbeat thread.

use logicontrol_common::{Clock, Micros, lock};
use logicontrol_ipc::{ClientConnection, ProtocolFault, RequestError, Response};
use logicontrol_protocol::ipc::ResultCode;
use logicontrol_protocol::ipc::frame::HeaderError;
use logicontrol_protocol::ipc::provider::{ProviderRequest, ProviderResponse};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::Duration;

/// How one exchange failed.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(super) enum Failure {
    /// The broker answered with a non-`Ok` status; the connection stays open.
    Refused(ResultCode),
    /// The connection is gone (transport error, timeout, protocol fault).
    Lost(ResultCode),
    /// The broker speaks another major version; the connection is gone.
    Incompatible,
}

/// Whether the connection is still usable. It only ever moves forward:
/// `Open` → `Closed` → `Incompatible` (a connection closed for any reason
/// stays incompatible once a reply showed another major version).
#[derive(Copy, Clone, Debug, Eq, PartialEq, PartialOrd, Ord)]
#[repr(u8)]
pub(super) enum ChannelState {
    /// The connection is open.
    Open = 0,
    /// The connection was dropped.
    Closed = 1,
    /// The connection was dropped after a reply showed another major version.
    Incompatible = 2,
}

impl ChannelState {
    const fn from_u8(value: u8) -> Self {
        match value {
            0 => Self::Open,
            1 => Self::Closed,
            _ => Self::Incompatible,
        }
    }
}

/// The connection and the time of the last request, behind one mutex shared
/// by the calling thread and the heartbeat thread.
pub(super) struct Channel {
    pub(super) connection: Option<ClientConnection>,
    pub(super) last_request: Micros,
}

/// One bound session's connection.
pub(super) struct Shared {
    pub(super) channel: Mutex<Channel>,
    /// A [`ChannelState`]. Read by `is_connected` without waiting for a
    /// request in flight, so it lives outside the channel mutex.
    state: AtomicU8,
    /// Deadline of every request on this connection.
    pub(super) deadline: Duration,
}

impl Shared {
    pub(super) fn new(connection: ClientConnection, now: Micros, deadline: Duration) -> Self {
        Self {
            channel: Mutex::new(Channel {
                connection: Some(connection),
                last_request: now,
            }),
            state: AtomicU8::new(ChannelState::Open as u8),
            deadline,
        }
    }

    pub(super) fn state(&self) -> ChannelState {
        ChannelState::from_u8(self.state.load(Ordering::SeqCst))
    }

    pub(super) fn is_open(&self) -> bool {
        self.state() == ChannelState::Open
    }

    /// Drops the connection (closing the pipe without Goodbye) and records
    /// why: `Closed` or `Incompatible`. Never moves the state backwards.
    pub(super) fn disconnect_locked(&self, channel: &mut Channel, why: ChannelState) {
        channel.connection = None;
        self.state
            .fetch_max(why.max(ChannelState::Closed) as u8, Ordering::SeqCst);
    }

    /// Encodes `request`, exchanges it and decodes the reply.
    pub(super) fn request(
        &self,
        clock: &dyn Clock,
        request: &ProviderRequest,
    ) -> Result<ProviderResponse, Failure> {
        // Shape errors are caught before anything is sent; the driver's own
        // checks make them unreachable in practice.
        let (opcode, payload) = request
            .encode()
            .map_err(|_| Failure::Refused(ResultCode::InvalidArgument))?;
        let mut channel = lock(&self.channel);
        self.exchange_locked(&mut channel, clock, opcode, &payload)
    }

    /// One request/response on the locked channel. Any failure other than a
    /// broker refusal drops the connection.
    pub(super) fn exchange_locked(
        &self,
        channel: &mut Channel,
        clock: &dyn Clock,
        opcode: u16,
        payload: &[u8],
    ) -> Result<ProviderResponse, Failure> {
        let now = clock.now();
        let Some(connection) = channel.connection.as_mut() else {
            return Err(Failure::Lost(ResultCode::SessionLost));
        };
        let result = connection.request(opcode, payload, self.deadline);
        channel.last_request = now;
        let failure = match result {
            Ok(Response {
                status: ResultCode::Ok,
                payload,
            }) => match ProviderResponse::decode(opcode, &payload) {
                Ok(response) => return Ok(response),
                // Wrong length, reserved bytes, an unknown device-state bit...
                Err(_) => Failure::Lost(ResultCode::SessionLost),
            },
            Ok(Response {
                status: ResultCode::VersionMismatch,
                ..
            }) => Failure::Incompatible,
            Ok(Response { status, .. }) => return Err(Failure::Refused(status)),
            // Nothing was sent and the connection is intact.
            Err(RequestError::PayloadTooLarge { .. }) => {
                return Err(Failure::Refused(ResultCode::InvalidArgument));
            }
            Err(RequestError::Protocol(ProtocolFault::Header(HeaderError::MajorMismatch {
                ..
            }))) => Failure::Incompatible,
            Err(RequestError::Timeout) => Failure::Lost(ResultCode::Timeout),
            Err(_) => Failure::Lost(ResultCode::SessionLost),
        };
        let why = if failure == Failure::Incompatible {
            ChannelState::Incompatible
        } else {
            ChannelState::Closed
        };
        self.disconnect_locked(channel, why);
        Err(failure)
    }
}

// The connection moves between the calling thread and the heartbeat thread.
const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Shared>();
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_channel_state_round_trips_and_only_moves_forward() {
        for state in [
            ChannelState::Open,
            ChannelState::Closed,
            ChannelState::Incompatible,
        ] {
            assert_eq!(ChannelState::from_u8(state as u8), state);
        }
        assert!(ChannelState::Open < ChannelState::Closed);
        assert!(ChannelState::Closed < ChannelState::Incompatible);
    }
}
