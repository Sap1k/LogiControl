// SPDX-License-Identifier: GPL-3.0-or-later

//! `IDirectInputEffectDriver` semantics, independent of the COM object in
//! [`crate::com`]. The behaviour follows the legacy C++ provider's
//! `EffectDriver` class; deliberate differences are marked where they occur.
//!
//! Every method returns a [`DiResult`]: `Ok` is `S_OK`, the only success
//! code an effect-driver method returns (as in the legacy driver), and `Err`
//! carries the failure HRESULT the game sees. The COM shim converts it once.
//!
//! One mutex guards the device binding and the backend together, so the
//! binding check and the broker call it authorises are atomic with respect to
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
    DIERR_INVALIDPARAM, DIERR_NOTINITIALIZED, DIERR_UNSUPPORTED, DiResult, E_FAIL, E_INVALIDARG,
    map_error,
};
use crate::marshal;
use logicontrol_common::{ignore_poison, lock};
use logicontrol_protocol::ipc::{StartFlags, limits::MAX_DEVICE_PATH_BYTES};
use logicontrol_protocol::model::{
    EffectPlaybackState, ProviderDeviceCommand, ProviderDeviceState,
};
use logicontrol_protocol::validate::MAXIMUM_EFFECTS_PER_SESSION;
use std::sync::Mutex;

/// `DIDRIVERVERSIONS.dwFirmwareRevision` and `dwHardwareRevision`, the
/// values the legacy provider reported.
pub const FIRMWARE_REVISION: u32 = 0x1322;
/// `DIDRIVERVERSIONS.dwFFDriverVersion`, the value the legacy provider
/// reported.
pub const DRIVER_VERSION: u32 = 0x0002_0000;
/// No effect handle: DirectInput never names an effect with 0, and the
/// backend never issues it.
const INVALID_EFFECT_HANDLE: u32 = 0;
/// At most this many UTF-16 units of the device path are read from the
/// caller. A path that long is necessarily over the 512-byte UTF-8 limit, so
/// it is still rejected (at bind time, as the legacy client did) without
/// scanning unbounded caller memory.
const MAX_DEVICE_PATH_UNITS: usize = MAX_DEVICE_PATH_BYTES + 1;

/// `DIGFFS_*` flags reported by `GetForceFeedbackState`: always powered, with
/// the safety switch off and the user switch on (as the legacy driver
/// reported), plus the broker's paused and actuator state.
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

/// `dwLoad` as a percentage of the 16 effect slots, `min(100, count * 100 / 16)`,
/// the legacy driver's formula.
///
/// Deliberate difference: the legacy C++ multiplied in unsigned 32 bits, so a
/// count above `u32::MAX / 100` wrapped (for example 42 949 673 reported 0 %).
/// The product is computed in 64 bits here; for every count up to 16, the
/// only counts a valid broker reports, the result is unchanged.
pub const fn device_load(downloaded_effect_count: u32) -> u32 {
    let load = downloaded_effect_count as u64 * 100 / MAXIMUM_EFFECTS_PER_SESSION as u64;
    if load < 100 { load as u32 } else { 100 }
}

/// `GetEffectStatus` flags for a playback state: `DIEGES_PLAYING` while the
/// effect is delayed, playing or paused, as the legacy driver reported.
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

/// `DISFFC_*` → device command. Only single-flag values are accepted, as in
/// the legacy driver; a combination is `None` (`E_INVALIDARG`).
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

/// The device DirectInput named in `DeviceID(begin = 1)`. Both parts are set
/// and cleared together.
struct Binding {
    /// DirectInput's external joystick ID (zero is a valid ID). Every method
    /// that takes an ID must be called with this one.
    external_id: u32,
    /// The HID device interface path, as UTF-16 without the terminator:
    /// non-empty and at most [`MAX_DEVICE_PATH_UNITS`] units.
    device_path: Vec<u16>,
}

struct State {
    /// `None` until `DeviceID(begin = 1)` and after `DeviceID(begin = 0)`.
    binding: Option<Binding>,
    backend: Box<dyn ProviderBackend>,
}

impl State {
    /// Whether `external_id` is the bound device's ID (never, while unbound).
    fn matches(&self, external_id: u32) -> bool {
        self.binding
            .as_ref()
            .is_some_and(|binding| binding.external_id == external_id)
    }

    /// Connects and binds the broker session if it is not open. DirectInput
    /// calls `DeviceID` before any effect call, so the broker is contacted
    /// lazily by the first call that needs it, as the legacy driver did.
    fn ensure_connected(&mut self) -> DiResult {
        if self.backend.is_connected() {
            return Ok(());
        }
        let Some(binding) = &self.binding else {
            return Err(DIERR_NOTINITIALIZED);
        };
        // The legacy client converted with WC_ERR_INVALID_CHARS and refused
        // more than 512 bytes, both as InvalidArgument.
        let path = String::from_utf16(&binding.device_path).map_err(|_| DIERR_INVALIDPARAM)?;
        if path.len() > MAX_DEVICE_PATH_BYTES {
            return Err(DIERR_INVALIDPARAM);
        }
        self.backend.connect_and_bind(&path).map_err(map_error)
    }

    fn start(&mut self, handle: u32, iterations: u32, flags: StartFlags) -> DiResult {
        self.ensure_connected()?;
        self.backend
            .start_effect(handle, iterations, flags.bits())
            .map_err(map_error)
    }

    /// Closes the broker session and forgets the binding.
    fn unbind(&mut self) {
        close_backend(self);
        self.binding = None;
    }
}

/// The state and behaviour behind one `IDirectInputEffectDriver` object.
pub struct DriverCore {
    state: Mutex<State>,
}

impl DriverCore {
    /// A driver with no device binding, using `backend` for broker calls.
    pub fn new(backend: Box<dyn ProviderBackend>) -> Self {
        Self {
            state: Mutex::new(State {
                binding: None,
                backend,
            }),
        }
    }

    /// `IDirectInputEffectDriver::DeviceID`.
    ///
    /// `begin == 0` closes the broker session and forgets the binding.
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
    ) -> DiResult {
        let mut state = lock(&self.state);
        if begin == 0 {
            state.unbind();
            return Ok(());
        }
        if init_info.is_null() {
            return Err(E_INVALIDARG);
        }
        // SAFETY: non-null; `dwSize` is the first field (offset 0, asserted in `di`).
        let declared_size = unsafe { init_info.cast::<u32>().read_unaligned() };
        if declared_size < di::DIHIDFFINITINFO_SIZE {
            return Err(E_INVALIDARG);
        }
        // SAFETY: `dwSize` covers the struct, so the pointer field is readable.
        let info = unsafe { init_info.read_unaligned() };
        let interface = info.pwszDeviceInterface.0.cast_const();
        if interface.is_null() {
            return Err(E_INVALIDARG);
        }
        // SAFETY: non-null NUL-terminated string by the caller contract; the
        // read stops at the terminator or after MAX_DEVICE_PATH_UNITS units.
        let device_path = unsafe { read_device_path(interface) };
        if device_path.is_empty() {
            return Err(E_INVALIDARG);
        }
        let same_path = state
            .binding
            .as_ref()
            .is_some_and(|binding| binding.device_path == device_path);
        if !same_path {
            // Deliberate difference: the legacy driver kept a session bound to
            // the previous path open and kept sending to it. Close it so the
            // next call binds the new device.
            close_backend(&mut state);
        }
        state.binding = Some(Binding {
            external_id,
            device_path,
        });
        Ok(())
    }

    /// `IDirectInputEffectDriver::GetVersions`: writes [`FIRMWARE_REVISION`]
    /// and [`DRIVER_VERSION`]. Needs no binding.
    ///
    /// # Safety
    ///
    /// `versions` must be null or point to a `DIDRIVERVERSIONS` whose `dwSize`
    /// is readable and which is writable when `dwSize` covers the struct.
    pub unsafe fn get_versions(&self, versions: *mut DIDRIVERVERSIONS) -> DiResult {
        if versions.is_null() {
            return Err(E_INVALIDARG);
        }
        // SAFETY: non-null; `dwSize` is at offset 0.
        let declared_size = unsafe { versions.cast::<u32>().read_unaligned() };
        if declared_size < di::DIDRIVERVERSIONS_SIZE {
            return Err(E_INVALIDARG);
        }
        // SAFETY: `dwSize` covers the struct, so these fields are writable.
        unsafe {
            (&raw mut (*versions).dwFirmwareRevision).write_unaligned(FIRMWARE_REVISION);
            (&raw mut (*versions).dwHardwareRevision).write_unaligned(FIRMWARE_REVISION);
            (&raw mut (*versions).dwFFDriverVersion).write_unaligned(DRIVER_VERSION);
        }
        Ok(())
    }

    /// `IDirectInputEffectDriver::Escape`: not supported, as in the legacy
    /// driver. The escape block is never read.
    pub fn escape(&self) -> DiResult {
        Err(DIERR_UNSUPPORTED)
    }

    /// `IDirectInputEffectDriver::SetGain`, `gain` in `0..=10_000`.
    pub fn set_gain(&self, external_id: u32, gain: u32) -> DiResult {
        let mut state = lock(&self.state);
        if !state.matches(external_id) || gain > 10_000 {
            return Err(E_INVALIDARG);
        }
        state.ensure_connected()?;
        state.backend.set_gain(gain).map_err(map_error)
    }

    /// `IDirectInputEffectDriver::SendForceFeedbackCommand`, one `DISFFC_*`
    /// flag (see [`device_command`]).
    pub fn send_force_feedback_command(&self, external_id: u32, command: u32) -> DiResult {
        let mut state = lock(&self.state);
        if !state.matches(external_id) {
            return Err(E_INVALIDARG);
        }
        let command = device_command(command).ok_or(E_INVALIDARG)?;
        state.ensure_connected()?;
        state.backend.device_command(command).map_err(map_error)
    }

    /// `IDirectInputEffectDriver::GetForceFeedbackState`: writes
    /// [`device_state_flags`] and [`device_load`] of the broker's state.
    ///
    /// # Safety
    ///
    /// `device_state` must be null or point to a `DIDEVICESTATE` whose `dwSize`
    /// is readable and which is writable when `dwSize` covers the struct.
    pub unsafe fn get_force_feedback_state(
        &self,
        external_id: u32,
        device_state: *mut DIDEVICESTATE,
    ) -> DiResult {
        let mut state = lock(&self.state);
        if !state.matches(external_id) || device_state.is_null() {
            return Err(E_INVALIDARG);
        }
        // SAFETY: non-null; `dwSize` is at offset 0.
        let declared_size = unsafe { device_state.cast::<u32>().read_unaligned() };
        if declared_size < di::DIDEVICESTATE_SIZE {
            return Err(E_INVALIDARG);
        }
        state.ensure_connected()?;
        let reported = state.backend.device_state().map_err(map_error)?;
        // SAFETY: `dwSize` covers the struct, so these fields are writable.
        unsafe {
            (&raw mut (*device_state).dwState).write_unaligned(device_state_flags(&reported));
            (&raw mut (*device_state).dwLoad)
                .write_unaligned(device_load(reported.downloaded_effect_count));
        }
        Ok(())
    }

    /// `IDirectInputEffectDriver::DownloadEffect`.
    ///
    /// `DIEP_NODOWNLOAD` validates only and leaves `*handle` alone. Otherwise
    /// the effect is upserted, the backend's handle is written to `*handle`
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
    ) -> DiResult {
        let mut state = lock(&self.state);
        if !state.matches(external_id) || handle.is_null() || effect.is_null() {
            return Err(E_INVALIDARG);
        }
        // SAFETY: forwarded caller contract for `effect`.
        let request = unsafe { marshal::marshal_download(effect_id, effect, flags) }?;
        state.ensure_connected()?;
        // SAFETY: `handle` is non-null and readable by the caller contract.
        let current = unsafe { handle.read_unaligned() };
        let effect = &request.effect;
        if request.validate_only {
            return state
                .backend
                .validate_effect(current, effect.mask, &effect.definition)
                .map_err(map_error);
        }
        let assigned = state
            .backend
            .upsert_effect(current, effect.mask, &effect.definition)
            .map_err(map_error)?;
        // SAFETY: `handle` is non-null and writable by the caller contract.
        unsafe { handle.write_unaligned(assigned) };
        if assigned == INVALID_EFFECT_HANDLE {
            return Err(E_FAIL);
        }
        if request.start {
            let mut start = StartFlags::empty();
            start.set(StartFlags::RESTART, request.restart);
            return state.start(assigned, 1, start);
        }
        Ok(())
    }

    /// `IDirectInputEffectDriver::DestroyEffect`.
    pub fn destroy_effect(&self, external_id: u32, handle: u32) -> DiResult {
        let mut state = lock(&self.state);
        if !state.matches(external_id) || handle == INVALID_EFFECT_HANDLE {
            return Err(E_INVALIDARG);
        }
        state.ensure_connected()?;
        state.backend.destroy_effect(handle).map_err(map_error)
    }

    /// `IDirectInputEffectDriver::StartEffect`. The OEM ABI order is mode,
    /// then iterations. `DIES_NODOWNLOAD` is accepted and ignored; restart is
    /// always requested.
    pub fn start_effect(
        &self,
        external_id: u32,
        handle: u32,
        mode: u32,
        iterations: u32,
    ) -> DiResult {
        let mut state = lock(&self.state);
        if !state.matches(external_id)
            || handle == INVALID_EFFECT_HANDLE
            || iterations == 0
            || mode & !(DIES_SOLO | DIES_NODOWNLOAD) != 0
        {
            return Err(E_INVALIDARG);
        }
        let mut flags = StartFlags::RESTART;
        flags.set(StartFlags::SOLO, mode & DIES_SOLO != 0);
        state.start(handle, iterations, flags)
    }

    /// `IDirectInputEffectDriver::StopEffect`.
    pub fn stop_effect(&self, external_id: u32, handle: u32) -> DiResult {
        let mut state = lock(&self.state);
        if !state.matches(external_id) || handle == INVALID_EFFECT_HANDLE {
            return Err(E_INVALIDARG);
        }
        state.ensure_connected()?;
        state.backend.stop_effect(handle).map_err(map_error)
    }

    /// `IDirectInputEffectDriver::GetEffectStatus`: writes
    /// [`effect_status_flags`] of the broker's playback state.
    ///
    /// # Safety
    ///
    /// `status` must be null or valid for writes of a `u32`.
    pub unsafe fn get_effect_status(
        &self,
        external_id: u32,
        handle: u32,
        status: *mut u32,
    ) -> DiResult {
        let mut state = lock(&self.state);
        if !state.matches(external_id) || handle == INVALID_EFFECT_HANDLE || status.is_null() {
            return Err(E_INVALIDARG);
        }
        state.ensure_connected()?;
        let playback = state.backend.effect_status(handle).map_err(map_error)?;
        // SAFETY: non-null and writable by the caller contract.
        unsafe { status.write_unaligned(effect_status_flags(playback)) };
        Ok(())
    }

    /// Final teardown, called by the COM object's `Drop` inside a panic
    /// guard: closes the broker session (as the legacy destructor did) and
    /// drops the backend now, leaving a [`DisconnectedBackend`] in its place,
    /// so that no backend code runs in this value's own drop glue.
    pub fn shutdown(&mut self) {
        let state = ignore_poison(self.state.get_mut());
        state.unbind();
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
        close_backend(ignore_poison(self.state.get_mut()));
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
