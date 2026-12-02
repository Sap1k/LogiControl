// SPDX-License-Identifier: GPL-3.0-or-later

//! What a [`PipeBackend`] is built from: the endpoint, the configuration and
//! the factory, and the Hello it sends.

use super::{HEARTBEAT_INTERVAL, PipeBackend, REQUEST_DEADLINE};
use crate::backend::{BackendFactory, ProviderBackend};
use logicontrol_common::{Clock, MonotonicClock};
use logicontrol_ipc::{InstanceName, NameError, PipeName};
use logicontrol_protocol::ipc::hello::{HELLO_BUILD_ID, HelloRequest, VERSION};
use logicontrol_protocol::ipc::{Arch, PROTOCOL_MINOR, Role};
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

/// The Hello this provider sends: role provider, this build's architecture,
/// protocol 2.0, the workspace version ([`VERSION`]) and this build's ID
/// ([`HELLO_BUILD_ID`], zeros for a development build).
pub const fn hello_request() -> HelloRequest {
    HelloRequest::new(
        Role::Provider,
        Arch::current(),
        PROTOCOL_MINOR,
        VERSION,
        HELLO_BUILD_ID,
    )
}

/// Which provider pipe to use.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Endpoint {
    /// The current user's provider pipe, in the test instance named by
    /// `LOGICONTROL_IPC_INSTANCE` if that is set. An invalid value is an error
    /// (the connect fails), never a fallback to the production pipe.
    Environment,
    /// The current user's provider pipe in this test instance.
    Instance(InstanceName),
}

impl Endpoint {
    pub(super) fn resolve(&self) -> Result<PipeName, NameError> {
        match self {
            Self::Environment => PipeName::from_env(Role::Provider),
            Self::Instance(instance) => PipeName::for_current_user(Role::Provider, Some(instance)),
        }
    }
}

/// Everything a [`PipeBackend`] needs from outside.
#[derive(Clone)]
pub struct PipeBackendConfig {
    /// The pipe to connect to; resolved on the first connect.
    pub endpoint: Endpoint,
    /// Monotonic time for the negative cache and the heartbeat's idle check.
    pub clock: Arc<dyn Clock>,
    /// A heartbeat is sent when no request was sent for this long (real time
    /// for the wait, `clock` time for the idle check).
    pub heartbeat_interval: Duration,
    /// Deadline of the Hello exchange and of every request
    /// ([`REQUEST_DEADLINE`] in production). Stopping the heartbeat waits at
    /// most twice this long.
    pub request_deadline: Duration,
}

impl PipeBackendConfig {
    /// What the DLL uses: [`Endpoint::Environment`], a [`MonotonicClock`],
    /// [`HEARTBEAT_INTERVAL`] and [`REQUEST_DEADLINE`].
    pub fn production() -> Self {
        Self {
            endpoint: Endpoint::Environment,
            clock: Arc::new(MonotonicClock::new()),
            heartbeat_interval: HEARTBEAT_INTERVAL,
            request_deadline: REQUEST_DEADLINE,
        }
    }
}

impl fmt::Debug for PipeBackendConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PipeBackendConfig")
            .field("endpoint", &self.endpoint)
            .field("heartbeat_interval", &self.heartbeat_interval)
            .field("request_deadline", &self.request_deadline)
            .finish_non_exhaustive()
    }
}

/// Creates one [`PipeBackend`] per COM driver object. Creating does nothing
/// but clone the configuration.
#[derive(Clone, Debug)]
pub struct PipeBackendFactory {
    config: PipeBackendConfig,
}

impl PipeBackendFactory {
    /// A factory of backends with this configuration.
    pub fn new(config: PipeBackendConfig) -> Self {
        Self { config }
    }
}

impl BackendFactory for PipeBackendFactory {
    fn create(&self) -> Box<dyn ProviderBackend> {
        Box::new(PipeBackend::new(self.config.clone()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hello_carries_this_builds_version_and_id() {
        let hello = hello_request();
        assert_eq!(hello.role(), Some(Role::Provider));
        assert_eq!(hello.arch(), Some(Arch::current()));
        assert_eq!(hello.client_version, VERSION);
        assert_eq!(hello.build_id, HELLO_BUILD_ID);
    }

    #[test]
    fn creating_a_backend_does_nothing() {
        let backend = PipeBackendFactory::new(PipeBackendConfig::production()).create();
        assert!(!backend.is_connected());
    }
}
