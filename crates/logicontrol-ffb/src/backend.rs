// SPDX-License-Identifier: GPL-3.0-or-later

//! The seam between the COM driver and the broker connection.
//!
//! The driver speaks only protocol types to its backend: nothing that crosses
//! this trait is derived from a native pointer layout. The real implementation
//! is the IPC v2 provider-pipe client in [`crate::pipe`], which
//! [`default_backend_factory`] returns. [`DisconnectedBackend`] ("no broker")
//! remains as the fallback the driver swaps in while it tears an object down.

use crate::pipe::{PipeBackendConfig, PipeBackendFactory};
use logicontrol_protocol::ipc::ResultCode;
use logicontrol_protocol::model::{
    EffectDefinition, EffectPlaybackState, EffectUpdateMask, ProviderDeviceCommand,
    ProviderDeviceState,
};
use std::sync::Arc;

/// The broker operations one DirectInput effect-driver object needs.
///
/// # Calling contract (what the driver guarantees)
///
/// - One backend belongs to exactly one COM driver object, and the driver
///   calls it only while holding that object's mutex: calls are never
///   concurrent, although they may come from any thread (`Send`).
/// - [`is_connected`](Self::is_connected) is asked before every operation that
///   needs the broker. When it returns `false` the driver calls
///   [`connect_and_bind`](Self::connect_and_bind) first and only proceeds on
///   `Ok`. Operations other than `connect_and_bind` and `close` are therefore
///   only called while connected, but an implementation must still fail
///   cleanly (for example with `SessionLost`) if called otherwise.
/// - [`close`](Self::close) is called on `DeviceID(begin = 0)` and when the
///   last COM reference is released (before the backend is dropped). It may be
///   called when not connected and must then do nothing. It is also called
///   when `DeviceID(begin = 1)` names a device path different from the one
///   already recorded, so that the next operation binds the new path.
/// - All arguments have already passed the provider's trust-boundary checks
///   (ranges as in `logicontrol_protocol::validate`, custom samples
///   `1..=4096`, device path `1..=512` UTF-8 bytes, handles non-zero where
///   the opcode requires it, `iterations >= 1`).
///
/// # Implementation requirements
///
/// - Creating a backend ([`BackendFactory::create`]) must be cheap and must
///   not perform I/O, spawn threads or block: it runs inside
///   `IClassFactory::CreateInstance` in the game process. Connect lazily in
///   `connect_and_bind`; start any heartbeat thread only once connected, and
///   stop and join it in `close`/`Drop`.
/// - Every call must be bounded in time (IPC v2: 50 ms connect wait, 250 ms
///   per request). DirectInput calls arrive on game threads.
/// - IPC v2 policies that belong to the connection live here, not in the
///   driver: the 1 s negative cache after a failed connect, closing the pipe
///   and reporting `SessionLost` on any transport error or deadline (so that a
///   later call reconnects), heartbeats every 100 ms while connected, and the
///   sticky `VersionMismatch` state (after a `VersionMismatch` Hello every call
///   keeps failing for the lifetime of the backend without reconnecting).
/// - Never panic on purpose. A panic is caught by the driver and reported to
///   the game as `E_UNEXPECTED`, but it leaves the backend in whatever state
///   it was in.
/// - Return `Err(ResultCode::Ok)` never; the driver treats it as `E_FAIL`.
pub trait ProviderBackend: Send {
    /// Whether a bound broker session is currently open.
    fn is_connected(&self) -> bool;

    /// Connects (Hello) and sends BindDevice with `device_path`, the HID device
    /// interface path DirectInput gave the provider in `DeviceID`. A no-op
    /// returning `Ok` if already connected.
    fn connect_and_bind(&mut self, device_path: &str) -> Result<(), ResultCode>;

    /// ValidateEffect: checks `definition` (merged with the stored effect when
    /// `handle != 0` and `mask` is partial) without changing broker state.
    fn validate_effect(
        &mut self,
        handle: u32,
        mask: EffectUpdateMask,
        definition: &EffectDefinition,
    ) -> Result<(), ResultCode>;

    /// UpsertEffect: creates (`handle == 0`) or updates an effect. Returns the
    /// broker's handle, which must be non-zero.
    fn upsert_effect(
        &mut self,
        handle: u32,
        mask: EffectUpdateMask,
        definition: &EffectDefinition,
    ) -> Result<u32, ResultCode>;

    /// StartEffect. `flags` holds `logicontrol_protocol::ipc::StartFlags` bits
    /// (`SOLO`, `RESTART`); `iterations` is at least 1 (`u32::MAX` is passed
    /// through unchanged, as DirectInput's `INFINITE`).
    fn start_effect(&mut self, handle: u32, iterations: u32, flags: u32) -> Result<(), ResultCode>;

    /// StopEffect.
    fn stop_effect(&mut self, handle: u32) -> Result<(), ResultCode>;

    /// DestroyEffect.
    fn destroy_effect(&mut self, handle: u32) -> Result<(), ResultCode>;

    /// QueryEffectStatus.
    fn effect_status(&mut self, handle: u32) -> Result<EffectPlaybackState, ResultCode>;

    /// SetGain, `0..=10_000`.
    fn set_gain(&mut self, gain: u32) -> Result<(), ResultCode>;

    /// DeviceCommand.
    fn device_command(&mut self, command: ProviderDeviceCommand) -> Result<(), ResultCode>;

    /// QueryDeviceState.
    fn device_state(&mut self) -> Result<ProviderDeviceState, ResultCode>;

    /// Goodbye and disconnect. Idempotent; must not fail or block unboundedly.
    fn close(&mut self);
}

/// Creates one backend per COM driver object.
pub trait BackendFactory: Send + Sync {
    /// Called once per `IClassFactory::CreateInstance`. See the implementation
    /// requirements on [`ProviderBackend`]: no I/O, no threads, no blocking.
    fn create(&self) -> Box<dyn ProviderBackend>;
}

/// Returns the factory the exported `DllGetClassObject` uses: provider-pipe
/// clients ([`PipeBackend`](crate::pipe::PipeBackend)) with the production
/// configuration (pipe from `LOGICONTROL_IPC_INSTANCE` or the production name,
/// monotonic clock, 100 ms heartbeat). Building it performs no I/O.
pub fn default_backend_factory() -> Arc<dyn BackendFactory> {
    Arc::new(PipeBackendFactory::new(PipeBackendConfig::production()))
}

/// Factory of [`DisconnectedBackend`]s.
#[derive(Copy, Clone, Debug, Default)]
pub struct DisconnectedBackendFactory;

impl BackendFactory for DisconnectedBackendFactory {
    fn create(&self) -> Box<dyn ProviderBackend> {
        Box::new(DisconnectedBackend)
    }
}

/// A backend with no broker behind it: never connected, and every operation
/// fails with [`ResultCode::SessionLost`] (`DIERR_INPUTLOST`).
#[derive(Copy, Clone, Debug, Default)]
pub struct DisconnectedBackend;

impl ProviderBackend for DisconnectedBackend {
    fn is_connected(&self) -> bool {
        false
    }

    fn connect_and_bind(&mut self, _device_path: &str) -> Result<(), ResultCode> {
        Err(ResultCode::SessionLost)
    }

    fn validate_effect(
        &mut self,
        _handle: u32,
        _mask: EffectUpdateMask,
        _definition: &EffectDefinition,
    ) -> Result<(), ResultCode> {
        Err(ResultCode::SessionLost)
    }

    fn upsert_effect(
        &mut self,
        _handle: u32,
        _mask: EffectUpdateMask,
        _definition: &EffectDefinition,
    ) -> Result<u32, ResultCode> {
        Err(ResultCode::SessionLost)
    }

    fn start_effect(
        &mut self,
        _handle: u32,
        _iterations: u32,
        _flags: u32,
    ) -> Result<(), ResultCode> {
        Err(ResultCode::SessionLost)
    }

    fn stop_effect(&mut self, _handle: u32) -> Result<(), ResultCode> {
        Err(ResultCode::SessionLost)
    }

    fn destroy_effect(&mut self, _handle: u32) -> Result<(), ResultCode> {
        Err(ResultCode::SessionLost)
    }

    fn effect_status(&mut self, _handle: u32) -> Result<EffectPlaybackState, ResultCode> {
        Err(ResultCode::SessionLost)
    }

    fn set_gain(&mut self, _gain: u32) -> Result<(), ResultCode> {
        Err(ResultCode::SessionLost)
    }

    fn device_command(&mut self, _command: ProviderDeviceCommand) -> Result<(), ResultCode> {
        Err(ResultCode::SessionLost)
    }

    fn device_state(&mut self) -> Result<ProviderDeviceState, ResultCode> {
        Err(ResultCode::SessionLost)
    }

    fn close(&mut self) {}
}
