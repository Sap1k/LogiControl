// SPDX-License-Identifier: GPL-3.0-or-later

//! `IDirectInputEffectDriver` semantics (port of the `EffectDriver` class in
//! `native/LogiControl.Ffb/src/LogiControlFfb.cpp`), independent of the COM
//! object in [`crate::com`].
//!
//! One mutex guards the device identity and the backend together, so the
//! identity check and the broker call it authorises are atomic with respect to
//! `DeviceID` on another thread (the object is registered `Both` and may be
//! called from any thread concurrently).

use crate::backend::{DisconnectedBackend, ProviderBackend};
use crate::di::{
    self, DIDEVICESTATE, DIDRIVERVERSIONS, DIEFFECT, DIEGES_PLAYING, DIES_NODOWNLOAD, DIES_SOLO,
    DIGFFS_ACTUATORSOFF, DIGFFS_ACTUATORSON, DIGFFS_PAUSED, DIGFFS_POWERON, DIGFFS_SAFETYSWITCHOFF,
    DIGFFS_USERFFSWITCHON, DIHIDFFINITINFO, DISFFC_CONTINUE, DISFFC_PAUSE, DISFFC_RESET,
    DISFFC_SETACTUATORSOFF, DISFFC_SETACTUATORSON, DISFFC_STOPALL,
};
use crate::guard;
use crate::hresult::{
    DIERR_INVALIDPARAM, DIERR_NOTINITIALIZED, DIERR_UNSUPPORTED, E_FAIL, E_INVALIDARG, HRESULT,
    S_OK, from_unit, map_error,
};
use crate::marshal;
use logicontrol_protocol::ipc::{limits::MAX_DEVICE_PATH_BYTES, start_flags};
use logicontrol_protocol::model::{
    EffectPlaybackState, ProviderDeviceCommand, ProviderDeviceState,
};
use logicontrol_protocol::validate::MAXIMUM_EFFECTS_PER_SESSION;
use std::sync::{Mutex, MutexGuard, PoisonError};

/// `DIDRIVERVERSIONS.dwFirmwareRevision` and `dwHardwareRevision`
/// (`LogiControlFfb.cpp:46`).
pub const FIRMWARE_REVISION: u32 = 0x1322;
/// `DIDRIVERVERSIONS.dwFFDriverVersion` (`LogiControlFfb.cpp:47`).
pub const DRIVER_VERSION: u32 = 0x0002_0000;
/// Windows joystick IDs include zero, so "no device" is a value outside the
/// whole `DWORD` domain (`LogiControlFfb.cpp:43-45`).
const UNINITIALIZED_DEVICE_ID: u64 = 1 << 32;
/// No effect handle (`LogiControlFfb.cpp:42`).
const INVALID_EFFECT_HANDLE: u32 = 0;
/// At most this many UTF-16 units of the device path are read from the
/// caller. A path that long is necessarily over the 512-byte UTF-8 limit, so
/// it is still rejected (at bind time, as the legacy client did) without
/// scanning unbounded caller memory.
const MAX_DEVICE_PATH_UNITS: usize = MAX_DEVICE_PATH_BYTES + 1;

/// `DIGFFS_*` flags reported by `GetForceFeedbackState`
/// (`LogiControlFfb.cpp:255-257`).
pub const fn device_state_flags(state: &ProviderDeviceState) -> u32 {
    let mut flags = DIGFFS_POWERON | DIGFFS_SAFETYSWITCHOFF | DIGFFS_USERFFSWITCHON;
    if state.paused {
        flags |= DIGFFS_PAUSED;
    }
    flags |= if state.actuators_enabled {
        DIGFFS_ACTUATORSON
    } else {
        DIGFFS_ACTUATORSOFF
    };
    flags
}

/// `dwLoad` as a percentage of the 16 effect slots, `min(100, count * 100 / 16)`
/// (`LogiControlFfb.cpp:258`).
///
/// Deliberate difference: the legacy C++ multiplied in unsigned 32 bits, so a
/// count above `u32::MAX / 100` wrapped (for example 42 949 673 reported 0 %).
/// The product is computed in 64 bits here; for every count up to 16, the
/// only counts a valid broker reports, the result is unchanged.
pub const fn device_load(downloaded_effect_count: u32) -> u32 {
    let load = downloaded_effect_count as u64 * 100 / MAXIMUM_EFFECTS_PER_SESSION as u64;
    if load < 100 { load as u32 } else { 100 }
}

/// `GetEffectStatus` flags for a playback state (`LogiControlFfb.cpp:346`).
pub const fn effect_status_flags(state: EffectPlaybackState) -> u32 {
    match state {
        EffectPlaybackState::Delayed
        | EffectPlaybackState::Playing
        | EffectPlaybackState::Paused => DIEGES_PLAYING,
        EffectPlaybackState::Downloaded
        | EffectPlaybackState::Stopped
        | EffectPlaybackState::Completed => 0,
    }
}

/// `DISFFC_*` → device command. Only single-flag values are accepted
/// (`LogiControlFfb.cpp:224-232`).
pub const fn device_command(disffc: u32) -> Option<ProviderDeviceCommand> {
    Some(match disffc {
        DISFFC_PAUSE => ProviderDeviceCommand::Pause,
        DISFFC_CONTINUE => ProviderDeviceCommand::Continue,
        DISFFC_SETACTUATORSON => ProviderDeviceCommand::ActuatorsOn,
        DISFFC_SETACTUATORSOFF => ProviderDeviceCommand::ActuatorsOff,
        DISFFC_STOPALL => ProviderDeviceCommand::StopAll,
        DISFFC_RESET => ProviderDeviceCommand::Reset,
        _ => return None,
    })
}

struct State {
    /// DirectInput's external joystick ID, or [`UNINITIALIZED_DEVICE_ID`].
    external_id: u64,
    /// The HID device interface path from `DeviceID`, as UTF-16 without the
    /// terminator (at most [`MAX_DEVICE_PATH_UNITS`] units). Empty: none.
    device_path: Vec<u16>,
    backend: Box<dyn ProviderBackend>,
}

impl State {
    fn matches(&self, external_id: u32) -> bool {
        self.external_id == u64::from(external_id)
    }

    /// `EnsureConnected` (`LogiControlFfb.cpp:353-364`): binds lazily on the
    /// first call that needs the broker.
    fn ensure_connected(&mut self) -> HRESULT {
        if self.backend.is_connected() {
            return S_OK;
        }
        if self.device_path.is_empty() {
            return DIERR_NOTINITIALIZED;
        }
        // The legacy client converted with WC_ERR_INVALID_CHARS and refused
        // more than 512 bytes, both as InvalidArgument.
        let Ok(path) = String::from_utf16(&self.device_path) else {
            return DIERR_INVALIDPARAM;
        };
        if path.len() > MAX_DEVICE_PATH_BYTES {
            return DIERR_INVALIDPARAM;
        }
        from_unit(self.backend.connect_and_bind(&path))
    }

    fn start(&mut self, handle: u32, iterations: u32, solo: bool, restart: bool) -> HRESULT {
        let connected = self.ensure_connected();
        if connected.is_err() {
            return connected;
        }
        let mut flags = 0;
        if solo {
            flags |= start_flags::SOLO;
        }
        if restart {
            flags |= start_flags::RESTART;
        }
        from_unit(self.backend.start_effect(handle, iterations, flags))
    }
}

/// The state and behaviour behind one `IDirectInputEffectDriver` object.
pub struct DriverCore {
    state: Mutex<State>,
}

impl DriverCore {
    /// A driver with no device identity, using `backend` for broker calls.
    pub fn new(backend: Box<dyn ProviderBackend>) -> Self {
        Self {
            state: Mutex::new(State {
                external_id: UNINITIALIZED_DEVICE_ID,
                device_path: Vec::new(),
                backend,
            }),
        }
    }

    /// Poison-tolerant: a caught panic must not make the object unusable.
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// `IDirectInputEffectDriver::DeviceID` (`LogiControlFfb.cpp:171-194`).
    ///
    /// `begin == 0` closes the broker session and forgets the identity.
    /// Otherwise only the device path and external ID are recorded; the
    /// broker is contacted lazily by the first call that needs it. A new
    /// path different from the recorded one first closes the session bound
    /// to the old path.
    ///
    /// # Safety
    ///
    /// `init_info` must be null or point to a readable `DIHIDFFINITINFO`
    /// whose `dwSize` field is readable, and whose `pwszDeviceInterface`, when
    /// `dwSize` covers the struct, is null or a readable NUL-terminated string.
    pub unsafe fn device_id(
        &self,
        external_id: u32,
        begin: u32,
        init_info: *const DIHIDFFINITINFO,
    ) -> HRESULT {
        let mut state = self.lock();
        if begin == 0 {
            close_backend(&mut state);
            state.device_path.clear();
            state.external_id = UNINITIALIZED_DEVICE_ID;
            return S_OK;
        }
        if init_info.is_null() {
            return E_INVALIDARG;
        }
        // SAFETY: non-null; `dwSize` is the first field (offset 0, asserted in `di`).
        let declared_size = unsafe { init_info.cast::<u32>().read_unaligned() };
        if declared_size < di::DIHIDFFINITINFO_SIZE {
            return E_INVALIDARG;
        }
        // SAFETY: `dwSize` covers the struct, so the pointer field is readable.
        let info = unsafe { init_info.read_unaligned() };
        let interface = info.pwszDeviceInterface.0.cast_const();
        if interface.is_null() {
            return E_INVALIDARG;
        }
        // SAFETY: non-null NUL-terminated string by the caller contract; the
        // read stops at the terminator or after MAX_DEVICE_PATH_UNITS units.
        let path = unsafe { read_device_path(interface) };
        if path.is_empty() {
            return E_INVALIDARG;
        }
        if state.device_path != path {
            // Deliberate difference: the legacy driver kept a session bound to
            // the previous path open and kept sending to it. Close it so the
            // next call binds the new device.
            close_backend(&mut state);
        }
        state.device_path = path;
        state.external_id = u64::from(external_id);
        S_OK
    }

    /// `IDirectInputEffectDriver::GetVersions` (`LogiControlFfb.cpp:196-203`).
    ///
    /// # Safety
    ///
    /// `versions` must be null or point to a `DIDRIVERVERSIONS` whose `dwSize`
    /// is readable and which is writable when `dwSize` covers the struct.
    pub unsafe fn get_versions(&self, versions: *mut DIDRIVERVERSIONS) -> HRESULT {
        if versions.is_null() {
            return E_INVALIDARG;
        }
        // SAFETY: non-null; `dwSize` is at offset 0.
        let declared_size = unsafe { versions.cast::<u32>().read_unaligned() };
        if declared_size < di::DIDRIVERVERSIONS_SIZE {
            return E_INVALIDARG;
        }
        // SAFETY: `dwSize` covers the struct, so these fields are writable.
        unsafe {
            (&raw mut (*versions).dwFirmwareRevision).write_unaligned(FIRMWARE_REVISION);
            (&raw mut (*versions).dwHardwareRevision).write_unaligned(FIRMWARE_REVISION);
            (&raw mut (*versions).dwFFDriverVersion).write_unaligned(DRIVER_VERSION);
        }
        S_OK
    }

    /// `IDirectInputEffectDriver::Escape`: not supported (`LogiControlFfb.cpp:205-208`).
    /// The escape block is never read.
    pub fn escape(&self) -> HRESULT {
        DIERR_UNSUPPORTED
    }

    /// `IDirectInputEffectDriver::SetGain` (`LogiControlFfb.cpp:210-218`).
    pub fn set_gain(&self, external_id: u32, gain: u32) -> HRESULT {
        let mut state = self.lock();
        if !state.matches(external_id) || gain > 10_000 {
            return E_INVALIDARG;
        }
        let connected = state.ensure_connected();
        if connected.is_err() {
            return connected;
        }
        from_unit(state.backend.set_gain(gain))
    }

    /// `IDirectInputEffectDriver::SendForceFeedbackCommand` (`LogiControlFfb.cpp:220-238`).
    pub fn send_force_feedback_command(&self, external_id: u32, command: u32) -> HRESULT {
        let mut state = self.lock();
        if !state.matches(external_id) {
            return E_INVALIDARG;
        }
        let Some(command) = device_command(command) else {
            return E_INVALIDARG;
        };
        let connected = state.ensure_connected();
        if connected.is_err() {
            return connected;
        }
        from_unit(state.backend.device_command(command))
    }

    /// `IDirectInputEffectDriver::GetForceFeedbackState` (`LogiControlFfb.cpp:240-260`).
    ///
    /// # Safety
    ///
    /// `device_state` must be null or point to a `DIDEVICESTATE` whose `dwSize`
    /// is readable and which is writable when `dwSize` covers the struct.
    pub unsafe fn get_force_feedback_state(
        &self,
        external_id: u32,
        device_state: *mut DIDEVICESTATE,
    ) -> HRESULT {
        let mut state = self.lock();
        if !state.matches(external_id) || device_state.is_null() {
            return E_INVALIDARG;
        }
        // SAFETY: non-null; `dwSize` is at offset 0.
        let declared_size = unsafe { device_state.cast::<u32>().read_unaligned() };
        if declared_size < di::DIDEVICESTATE_SIZE {
            return E_INVALIDARG;
        }
        let connected = state.ensure_connected();
        if connected.is_err() {
            return connected;
        }
        let reported = match state.backend.device_state() {
            Ok(reported) => reported,
            Err(code) => return map_error(code),
        };
        // SAFETY: `dwSize` covers the struct, so these fields are writable.
        unsafe {
            (&raw mut (*device_state).dwState).write_unaligned(device_state_flags(&reported));
            (&raw mut (*device_state).dwLoad)
                .write_unaligned(device_load(reported.downloaded_effect_count));
        }
        S_OK
    }

    /// `IDirectInputEffectDriver::DownloadEffect` (`LogiControlFfb.cpp:262-306`).
    ///
    /// `DIEP_NODOWNLOAD` validates only and leaves `*handle` alone. Otherwise
    /// the effect is upserted, the broker's handle is written to `*handle`
    /// (also when it is the invalid handle 0, which then fails with `E_FAIL`),
    /// and `DIEP_START` starts it once with restart unless `DIEP_NORESTART`.
    ///
    /// # Safety
    ///
    /// `handle` must be null or valid for reads and writes of a `u32`;
    /// `effect` as for [`marshal::marshal_effect`].
    pub unsafe fn download_effect(
        &self,
        external_id: u32,
        effect_id: u32,
        handle: *mut u32,
        effect: *const DIEFFECT,
        flags: u32,
    ) -> HRESULT {
        let mut state = self.lock();
        if !state.matches(external_id) || handle.is_null() || effect.is_null() {
            return E_INVALIDARG;
        }
        // SAFETY: forwarded caller contract for `effect`.
        let request = match unsafe { marshal::marshal_download(effect_id, effect, flags) } {
            Ok(request) => request,
            Err(error) => return error,
        };
        let connected = state.ensure_connected();
        if connected.is_err() {
            return connected;
        }
        // SAFETY: `handle` is non-null and readable by the caller contract.
        let current = unsafe { handle.read_unaligned() };
        let effect = &request.effect;
        if request.validate_only {
            return from_unit(state.backend.validate_effect(
                current,
                effect.mask,
                &effect.definition,
            ));
        }
        let assigned = match state
            .backend
            .upsert_effect(current, effect.mask, &effect.definition)
        {
            Ok(assigned) => assigned,
            Err(code) => return map_error(code),
        };
        // SAFETY: `handle` is non-null and writable by the caller contract.
        unsafe { handle.write_unaligned(assigned) };
        if assigned == INVALID_EFFECT_HANDLE {
            return E_FAIL;
        }
        if request.start {
            return state.start(assigned, 1, false, request.restart);
        }
        S_OK
    }

    /// `IDirectInputEffectDriver::DestroyEffect` (`LogiControlFfb.cpp:308-312`).
    pub fn destroy_effect(&self, external_id: u32, handle: u32) -> HRESULT {
        let mut state = self.lock();
        if !state.matches(external_id) || handle == INVALID_EFFECT_HANDLE {
            return E_INVALIDARG;
        }
        let connected = state.ensure_connected();
        if connected.is_err() {
            return connected;
        }
        from_unit(state.backend.destroy_effect(handle))
    }

    /// `IDirectInputEffectDriver::StartEffect` (`LogiControlFfb.cpp:314-323`).
    /// The OEM ABI order is mode, then iterations. `DIES_NODOWNLOAD` is
    /// accepted and ignored; restart is always requested.
    pub fn start_effect(
        &self,
        external_id: u32,
        handle: u32,
        mode: u32,
        iterations: u32,
    ) -> HRESULT {
        let mut state = self.lock();
        if !state.matches(external_id)
            || handle == INVALID_EFFECT_HANDLE
            || iterations == 0
            || mode & !(DIES_SOLO | DIES_NODOWNLOAD) != 0
        {
            return E_INVALIDARG;
        }
        state.start(handle, iterations, mode & DIES_SOLO != 0, true)
    }

    /// `IDirectInputEffectDriver::StopEffect` (`LogiControlFfb.cpp:325-329`).
    pub fn stop_effect(&self, external_id: u32, handle: u32) -> HRESULT {
        let mut state = self.lock();
        if !state.matches(external_id) || handle == INVALID_EFFECT_HANDLE {
            return E_INVALIDARG;
        }
        let connected = state.ensure_connected();
        if connected.is_err() {
            return connected;
        }
        from_unit(state.backend.stop_effect(handle))
    }

    /// `IDirectInputEffectDriver::GetEffectStatus` (`LogiControlFfb.cpp:331-348`).
    ///
    /// # Safety
    ///
    /// `status` must be null or valid for writes of a `u32`.
    pub unsafe fn get_effect_status(
        &self,
        external_id: u32,
        handle: u32,
        status: *mut u32,
    ) -> HRESULT {
        let mut state = self.lock();
        if !state.matches(external_id) || handle == INVALID_EFFECT_HANDLE || status.is_null() {
            return E_INVALIDARG;
        }
        let connected = state.ensure_connected();
        if connected.is_err() {
            return connected;
        }
        let playback = match state.backend.effect_status(handle) {
            Ok(playback) => playback,
            Err(code) => return map_error(code),
        };
        // SAFETY: non-null and writable by the caller contract.
        unsafe { status.write_unaligned(effect_status_flags(playback)) };
        S_OK
    }
}

impl DriverCore {
    /// Final teardown, called by the COM object's `Drop` inside a panic
    /// guard: closes the broker session (legacy destructor) and drops the
    /// backend now, leaving a [`DisconnectedBackend`] in its place, so that no
    /// backend code runs in this value's own drop glue.
    pub fn shutdown(&mut self) {
        let state = self.state.get_mut().unwrap_or_else(PoisonError::into_inner);
        close_backend(state);
        state.device_path.clear();
        state.external_id = UNINITIALIZED_DEVICE_ID;
        drop(std::mem::replace(
            &mut state.backend,
            Box::new(DisconnectedBackend),
        ));
    }
}

impl Drop for DriverCore {
    /// Closes the broker session if [`shutdown`](Self::shutdown) has not
    /// already done so (`close` is idempotent).
    fn drop(&mut self) {
        let state = self.state.get_mut().unwrap_or_else(PoisonError::into_inner);
        close_backend(state);
    }
}

/// Closes the backend; a panic inside it is contained here so that `DeviceID`
/// and `Release` always complete their own bookkeeping.
fn close_backend(state: &mut State) {
    guard::value((), || state.backend.close());
}

/// Copies a NUL-terminated UTF-16 string, reading at most
/// [`MAX_DEVICE_PATH_UNITS`] units.
///
/// # Safety
///
/// `text` must be non-null and readable up to and including its terminator
/// or [`MAX_DEVICE_PATH_UNITS`] units, whichever comes first.
unsafe fn read_device_path(text: *const u16) -> Vec<u16> {
    let mut path = Vec::new();
    while path.len() < MAX_DEVICE_PATH_UNITS {
        // SAFETY: every earlier unit was non-NUL and `path.len()` is below the
        // bound, so this unit is still within the caller's string.
        let unit = unsafe { text.add(path.len()).read_unaligned() };
        if unit == 0 {
            break;
        }
        path.push(unit);
    }
    path
}
