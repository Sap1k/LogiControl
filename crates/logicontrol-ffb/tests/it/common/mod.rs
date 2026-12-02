// SPDX-License-Identifier: GPL-3.0-or-later

//! Shared test support: a recording fake backend, raw COM call helpers that go
//! through the `windows` crate's vtable definitions, guard-page buffers, and
//! fixture loading. Nothing here touches DirectInput, HID or the registry.

use core::ffi::c_void;
use logicontrol_ffb::backend::{BackendFactory, ProviderBackend};
use logicontrol_ffb::com;
use logicontrol_ffb::hresult::HRESULT;
use logicontrol_ipc::InstanceName;
pub use logicontrol_ipc::testing::{Action, RecordedRequest, ScriptedServer};
use logicontrol_protocol::ipc::ResultCode;
use logicontrol_protocol::ipc::{DeviceStateFlags, Role, StartFlags, opcode};
use logicontrol_protocol::model::{
    EffectDefinition, EffectPlaybackState, EffectUpdateMask, ProviderDeviceCommand,
    ProviderDeviceState,
};
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use windows::Win32::Devices::HumanInterfaceDevice::{
    DIDEVICESTATE, DIDRIVERVERSIONS, DIEFFECT, DIHIDFFINITINFO, IDirectInputEffectDriver,
    IDirectInputEffectDriver_Vtbl,
};
use windows::Win32::System::Com::{IClassFactory, IClassFactory_Vtbl};
use windows::Win32::System::Memory::{
    MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_NOACCESS, PAGE_PROTECTION_FLAGS, PAGE_READWRITE,
    VirtualAlloc, VirtualFree, VirtualProtect,
};
use windows::core::{BOOL, GUID, IUnknown_Vtbl, Interface, PWSTR};

// ---------------------------------------------------------------------------
// Fixtures.

pub fn fixture(name: &str) -> serde_json::Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/legacy")
        .join(name);
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

pub fn layout_fixture() -> serde_json::Value {
    if cfg!(target_pointer_width = "64") {
        fixture("di_layout.x64.json")
    } else {
        fixture("di_layout.x86.json")
    }
}

/// Parses `"0x8007001E"` style hex.
pub fn parse_hex(text: &str) -> u32 {
    u32::from_str_radix(text.trim_start_matches("0x").trim_start_matches("0X"), 16)
        .unwrap_or_else(|e| panic!("{text}: {e}"))
}

// ---------------------------------------------------------------------------
// Effect IDs.

/// DirectInput effect IDs, looked up in the protocol crate's registration
/// table (the single source of truth; pinned against the fixtures by
/// `fixtures.rs`).
pub mod effect_id {
    use logicontrol_protocol::model::ForceEffectKind;
    use logicontrol_protocol::provider_registry::EFFECT_REGISTRATIONS;

    fn of(kind: ForceEffectKind) -> u32 {
        EFFECT_REGISTRATIONS
            .iter()
            .find(|registration| registration.kind == kind)
            .map(|registration| registration.effect_id)
            .unwrap_or_else(|| panic!("{kind:?} is not registered"))
    }

    pub fn constant() -> u32 {
        of(ForceEffectKind::Constant)
    }
    pub fn ramp() -> u32 {
        of(ForceEffectKind::Ramp)
    }
    pub fn square() -> u32 {
        of(ForceEffectKind::Square)
    }
    pub fn sine() -> u32 {
        of(ForceEffectKind::Sine)
    }
    pub fn triangle() -> u32 {
        of(ForceEffectKind::Triangle)
    }
    pub fn sawtooth_up() -> u32 {
        of(ForceEffectKind::SawtoothUp)
    }
    pub fn sawtooth_down() -> u32 {
        of(ForceEffectKind::SawtoothDown)
    }
    pub fn spring() -> u32 {
        of(ForceEffectKind::Spring)
    }
    pub fn damper() -> u32 {
        of(ForceEffectKind::Damper)
    }
    pub fn inertia() -> u32 {
        of(ForceEffectKind::Inertia)
    }
    pub fn friction() -> u32 {
        of(ForceEffectKind::Friction)
    }
    pub fn custom_force() -> u32 {
        of(ForceEffectKind::Custom)
    }
}

// ---------------------------------------------------------------------------
// Fake backend.

/// One recorded backend call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Call {
    Connect(String),
    Validate {
        handle: u32,
        mask: EffectUpdateMask,
        definition: EffectDefinition,
    },
    Upsert {
        handle: u32,
        mask: EffectUpdateMask,
        definition: EffectDefinition,
    },
    Start {
        handle: u32,
        iterations: u32,
        flags: StartFlags,
    },
    Stop(u32),
    Destroy(u32),
    Status(u32),
    SetGain(u32),
    Command(ProviderDeviceCommand),
    State,
    Close,
}

/// Programmable responses and the call log, shared between a test and every
/// backend its factory creates.
#[derive(Debug)]
pub struct FakeState {
    pub calls: Vec<Call>,
    pub connected: bool,
    pub connects: u32,
    pub closes: u32,
    pub bound_path: Option<String>,
    /// Set when an operation other than connect/close ran while disconnected,
    /// or when two calls overlapped.
    pub violations: Vec<String>,
    pub created: u32,
    pub dropped: u32,

    pub connect_result: Result<(), ResultCode>,
    pub upsert_result: Result<u32, ResultCode>,
    pub unit_result: Result<(), ResultCode>,
    pub status_result: Result<EffectPlaybackState, ResultCode>,
    pub state_result: Result<ProviderDeviceState, ResultCode>,
    /// Name of an operation that panics when called.
    pub panic_on: Option<&'static str>,
    pub panic_in_create: bool,
}

impl Default for FakeState {
    fn default() -> Self {
        Self {
            calls: Vec::new(),
            connected: false,
            connects: 0,
            closes: 0,
            bound_path: None,
            violations: Vec::new(),
            created: 0,
            dropped: 0,
            connect_result: Ok(()),
            // Same canned answers as the legacy ProviderIdentityTests fake:
            // handle 1, playback byte 1, and an all-zero device state.
            upsert_result: Ok(1),
            unit_result: Ok(()),
            status_result: Ok(EffectPlaybackState::Delayed),
            state_result: Ok(ProviderDeviceState::default()),
            panic_on: None,
            panic_in_create: false,
        }
    }
}

#[derive(Clone, Default)]
pub struct Fake {
    pub state: Arc<Mutex<FakeState>>,
    busy: Arc<AtomicBool>,
}

impl Fake {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn lock(&self) -> MutexGuard<'_, FakeState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn factory(&self) -> Arc<dyn BackendFactory> {
        Arc::new(self.clone())
    }

    // Only the separate `com_inprocess` binary calls this.
    #[allow(dead_code)]
    pub fn calls(&self) -> Vec<Call> {
        self.lock().calls.clone()
    }

    // Only the separate `com_inprocess` binary calls this.
    #[allow(dead_code)]
    pub fn take_calls(&self) -> Vec<Call> {
        std::mem::take(&mut self.lock().calls)
    }
}

impl BackendFactory for Fake {
    fn create(&self) -> Box<dyn ProviderBackend> {
        let mut state = self.lock();
        if state.panic_in_create {
            drop(state);
            panic!("fake factory panic (test)");
        }
        state.created += 1;
        Box::new(FakeBackend(self.clone()))
    }
}

pub struct FakeBackend(Fake);

/// Detects overlapping calls into one backend.
struct Busy<'a>(&'a AtomicBool);

impl Drop for Busy<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

impl FakeBackend {
    fn enter(
        &self,
        name: &'static str,
        needs_connection: bool,
        call: Option<Call>,
    ) -> MutexGuard<'_, FakeState> {
        let mut state = self.0.lock();
        if needs_connection && !state.connected {
            state.violations.push(format!("{name} while disconnected"));
        }
        if let Some(call) = call {
            state.calls.push(call);
        }
        if state.panic_on == Some(name) {
            drop(state);
            panic!("fake backend panic in {name} (test)");
        }
        state
    }

    fn busy(&self) -> Busy<'_> {
        if self.0.busy.swap(true, Ordering::SeqCst) {
            self.0
                .lock()
                .violations
                .push("overlapping backend calls".to_owned());
        }
        Busy(&self.0.busy)
    }
}

impl Drop for FakeBackend {
    fn drop(&mut self) {
        self.0.lock().dropped += 1;
    }
}

impl ProviderBackend for FakeBackend {
    fn is_connected(&self) -> bool {
        self.0.lock().connected
    }

    fn connect_and_bind(&mut self, device_path: &str) -> Result<(), ResultCode> {
        let _busy = self.busy();
        let mut state = self.enter(
            "connect",
            false,
            Some(Call::Connect(device_path.to_owned())),
        );
        state.connects += 1;
        let result = state.connect_result;
        if result.is_ok() {
            state.connected = true;
            state.bound_path = Some(device_path.to_owned());
        }
        result
    }

    fn validate_effect(
        &mut self,
        handle: u32,
        mask: EffectUpdateMask,
        definition: &EffectDefinition,
    ) -> Result<(), ResultCode> {
        let _busy = self.busy();
        let call = Call::Validate {
            handle,
            mask,
            definition: definition.clone(),
        };
        self.enter("validate", true, Some(call)).unit_result
    }

    fn upsert_effect(
        &mut self,
        handle: u32,
        mask: EffectUpdateMask,
        definition: &EffectDefinition,
    ) -> Result<u32, ResultCode> {
        let _busy = self.busy();
        let call = Call::Upsert {
            handle,
            mask,
            definition: definition.clone(),
        };
        self.enter("upsert", true, Some(call)).upsert_result
    }

    fn start_effect(
        &mut self,
        handle: u32,
        iterations: u32,
        flags: StartFlags,
    ) -> Result<(), ResultCode> {
        let _busy = self.busy();
        let call = Call::Start {
            handle,
            iterations,
            flags,
        };
        self.enter("start", true, Some(call)).unit_result
    }

    fn stop_effect(&mut self, handle: u32) -> Result<(), ResultCode> {
        let _busy = self.busy();
        self.enter("stop", true, Some(Call::Stop(handle)))
            .unit_result
    }

    fn destroy_effect(&mut self, handle: u32) -> Result<(), ResultCode> {
        let _busy = self.busy();
        self.enter("destroy", true, Some(Call::Destroy(handle)))
            .unit_result
    }

    fn effect_status(&mut self, handle: u32) -> Result<EffectPlaybackState, ResultCode> {
        let _busy = self.busy();
        self.enter("status", true, Some(Call::Status(handle)))
            .status_result
    }

    fn set_gain(&mut self, gain: u32) -> Result<(), ResultCode> {
        let _busy = self.busy();
        self.enter("set_gain", true, Some(Call::SetGain(gain)))
            .unit_result
    }

    fn device_command(&mut self, command: ProviderDeviceCommand) -> Result<(), ResultCode> {
        let _busy = self.busy();
        self.enter("command", true, Some(Call::Command(command)))
            .unit_result
    }

    fn device_state(&mut self) -> Result<ProviderDeviceState, ResultCode> {
        let _busy = self.busy();
        self.enter("state", true, Some(Call::State)).state_result
    }

    fn close(&mut self) {
        let _busy = self.busy();
        let mut state = self.enter("close", false, None);
        if state.connected {
            state.closes += 1;
            state.calls.push(Call::Close);
        }
        state.connected = false;
    }
}

// ---------------------------------------------------------------------------
// Raw COM calls through the windows crate's vtable definitions.

pub const CLSID: GUID = GUID::from_u128(0x32fc17a4_0050_419a_bb41_59b228b5cff4);

pub fn iid_class_factory() -> GUID {
    IClassFactory::IID
}

pub fn iid_driver() -> GUID {
    IDirectInputEffectDriver::IID
}

/// Reads the vtable of a COM pointer.
///
/// # Safety
///
/// `this` must be a live COM interface pointer whose vtable has layout `V`.
unsafe fn vtbl<'a, V>(this: *mut c_void) -> &'a V {
    // SAFETY: caller contract.
    unsafe { &**this.cast::<*const V>() }
}

/// An owned `IClassFactory` pointer (one reference), used through raw calls.
pub struct Factory(pub *mut c_void);

impl Factory {
    pub fn vtbl(&self) -> &IClassFactory_Vtbl {
        // SAFETY: we hold a reference to a live IClassFactory.
        unsafe { vtbl(self.0) }
    }

    pub fn create_instance(&self, outer: *mut c_void, iid: &GUID) -> (HRESULT, *mut c_void) {
        let mut object = core::ptr::without_provenance_mut::<c_void>(0x1234);
        // SAFETY: live factory; valid pointers to an IID and an out slot.
        let hr = unsafe { (self.vtbl().CreateInstance)(self.0, outer, iid, &mut object) };
        (hr, object)
    }

    pub fn create_driver(&self) -> Driver {
        let (hr, object) = self.create_instance(core::ptr::null_mut(), &iid_driver());
        assert_eq!(hr, HRESULT(0), "CreateInstance");
        assert!(!object.is_null());
        Driver(object)
    }

    // Only the separate `com_inprocess` binary calls this.
    #[allow(dead_code)]
    pub fn lock_server(&self, lock: bool) -> HRESULT {
        // SAFETY: live factory.
        unsafe { (self.vtbl().LockServer)(self.0, BOOL::from(lock)) }
    }

    pub fn unknown(&self) -> &IUnknown_Vtbl {
        &self.vtbl().base__
    }

    // Only the separate `com_inprocess` binary calls this.
    #[allow(dead_code)]
    pub fn query_interface(&self, iid: &GUID) -> (HRESULT, *mut c_void) {
        let mut object = core::ptr::without_provenance_mut::<c_void>(0x1234);
        // SAFETY: live object; valid IID and out slot.
        let hr = unsafe { (self.unknown().QueryInterface)(self.0, iid, &mut object) };
        (hr, object)
    }

    // Only the separate `com_inprocess` binary calls this.
    #[allow(dead_code)]
    pub fn add_ref(&self) -> u32 {
        // SAFETY: live object.
        unsafe { (self.unknown().AddRef)(self.0) }
    }

    // Only the separate `com_inprocess` binary calls this.
    #[allow(dead_code)]
    /// Releases one reference without consuming `self` (for refcount tests).
    pub fn release_one(&self) -> u32 {
        // SAFETY: live object; the caller keeps at least one reference.
        unsafe { (self.unknown().Release)(self.0) }
    }

    pub fn release(self) -> u32 {
        let this = std::mem::ManuallyDrop::new(self);
        // SAFETY: we own this reference and give it up here.
        unsafe { (this.unknown().Release)(this.0) }
    }
}

/// An owned `IDirectInputEffectDriver` pointer (one reference).
pub struct Driver(pub *mut c_void);

// SAFETY: the provider object is registered free-threaded (`Both`) and is
// designed to be called from any thread; the tests rely on exactly that.
unsafe impl Send for Driver {}
// SAFETY: as above.
unsafe impl Sync for Driver {}

impl Driver {
    pub fn vtbl(&self) -> &IDirectInputEffectDriver_Vtbl {
        // SAFETY: we hold a reference to a live driver.
        unsafe { vtbl(self.0) }
    }

    // Only the separate `com_inprocess` binary calls this.
    #[allow(dead_code)]
    pub fn query_interface(&self, iid: &GUID) -> (HRESULT, *mut c_void) {
        let mut object = core::ptr::without_provenance_mut::<c_void>(0x1234);
        // SAFETY: live object; valid IID and out slot.
        let hr = unsafe { (self.vtbl().base__.QueryInterface)(self.0, iid, &mut object) };
        (hr, object)
    }

    // Only the separate `com_inprocess` binary calls this.
    #[allow(dead_code)]
    pub fn add_ref(&self) -> u32 {
        // SAFETY: live object.
        unsafe { (self.vtbl().base__.AddRef)(self.0) }
    }

    // Only the separate `com_inprocess` binary calls this.
    #[allow(dead_code)]
    pub fn release_one(&self) -> u32 {
        // SAFETY: live object; the caller keeps at least one reference.
        unsafe { (self.vtbl().base__.Release)(self.0) }
    }

    pub fn release(self) -> u32 {
        let this = std::mem::ManuallyDrop::new(self);
        // SAFETY: we own this reference and give it up here.
        unsafe { (this.vtbl().base__.Release)(this.0) }
    }

    pub fn device_id_raw(&self, external_id: u32, begin: u32, init: *mut c_void) -> HRESULT {
        // SAFETY: live driver; `init` is supplied by the test (possibly hostile on purpose).
        unsafe { (self.vtbl().DeviceID)(self.0, 0x0800, external_id, begin, 0, init) }
    }

    /// `DeviceID(begin = 1)` with a well-formed init block for `path`.
    pub fn device_id(&self, external_id: u32, path: &str) -> HRESULT {
        let mut wide: Vec<u16> = path.encode_utf16().chain(Some(0)).collect();
        let mut init = DIHIDFFINITINFO {
            dwSize: size_of::<DIHIDFFINITINFO>() as u32,
            pwszDeviceInterface: PWSTR(wide.as_mut_ptr()),
            GuidInstance: GUID::zeroed(),
        };
        self.device_id_raw(external_id, 1, (&raw mut init).cast())
    }

    pub fn close_device(&self, external_id: u32) -> HRESULT {
        self.device_id_raw(external_id, 0, core::ptr::null_mut())
    }

    pub fn get_versions_raw(&self, versions: *mut DIDRIVERVERSIONS) -> HRESULT {
        // SAFETY: live driver; pointer supplied by the test.
        unsafe { (self.vtbl().GetVersions)(self.0, versions) }
    }

    pub fn escape(&self, external_id: u32) -> HRESULT {
        // SAFETY: live driver; the provider never reads the escape block.
        unsafe { (self.vtbl().Escape)(self.0, external_id, 1, core::ptr::null_mut()) }
    }

    pub fn set_gain(&self, external_id: u32, gain: u32) -> HRESULT {
        // SAFETY: live driver.
        unsafe { (self.vtbl().SetGain)(self.0, external_id, gain) }
    }

    pub fn command(&self, external_id: u32, command: u32) -> HRESULT {
        // SAFETY: live driver.
        unsafe { (self.vtbl().SendForceFeedbackCommand)(self.0, external_id, command) }
    }

    pub fn state_raw(&self, external_id: u32, state: *mut DIDEVICESTATE) -> HRESULT {
        // SAFETY: live driver; pointer supplied by the test.
        unsafe { (self.vtbl().GetForceFeedbackState)(self.0, external_id, state) }
    }

    pub fn state(&self, external_id: u32) -> (HRESULT, DIDEVICESTATE) {
        let mut state = DIDEVICESTATE {
            dwSize: size_of::<DIDEVICESTATE>() as u32,
            dwState: 0xDEAD,
            dwLoad: 0xBEEF,
        };
        let hr = self.state_raw(external_id, &mut state);
        (hr, state)
    }

    pub fn download_raw(
        &self,
        external_id: u32,
        effect_id: u32,
        handle: *mut u32,
        effect: *mut DIEFFECT,
        flags: u32,
    ) -> HRESULT {
        // SAFETY: live driver; pointers supplied by the test.
        unsafe {
            (self.vtbl().DownloadEffect)(self.0, external_id, effect_id, handle, effect, flags)
        }
    }

    pub fn download(
        &self,
        external_id: u32,
        effect_id: u32,
        handle: &mut u32,
        effect: &mut DIEFFECT,
        flags: u32,
    ) -> HRESULT {
        self.download_raw(external_id, effect_id, handle, effect, flags)
    }

    pub fn destroy(&self, external_id: u32, handle: u32) -> HRESULT {
        // SAFETY: live driver.
        unsafe { (self.vtbl().DestroyEffect)(self.0, external_id, handle) }
    }

    pub fn start(&self, external_id: u32, handle: u32, mode: u32, iterations: u32) -> HRESULT {
        // SAFETY: live driver.
        unsafe { (self.vtbl().StartEffect)(self.0, external_id, handle, mode, iterations) }
    }

    pub fn stop(&self, external_id: u32, handle: u32) -> HRESULT {
        // SAFETY: live driver.
        unsafe { (self.vtbl().StopEffect)(self.0, external_id, handle) }
    }

    pub fn status_raw(&self, external_id: u32, handle: u32, status: *mut u32) -> HRESULT {
        // SAFETY: live driver; pointer supplied by the test.
        unsafe { (self.vtbl().GetEffectStatus)(self.0, external_id, handle, status) }
    }

    pub fn status(&self, external_id: u32, handle: u32) -> (HRESULT, u32) {
        let mut status = 0xDEAD_BEEF;
        let hr = self.status_raw(external_id, handle, &mut status);
        (hr, status)
    }
}

/// `DllGetClassObject` with `fake` as the backend factory.
pub fn factory_with(fake: &Fake) -> Factory {
    factory_from(fake.factory())
}

/// A driver backed by `backends`, created through the real class factory.
pub fn driver_from(backends: Arc<dyn BackendFactory>) -> Driver {
    let factory = factory_from(backends);
    let driver = factory.create_driver();
    assert_eq!(factory.release(), 0);
    driver
}

/// `DllGetClassObject` with an explicit backend factory.
pub fn factory_from(factory: Arc<dyn BackendFactory>) -> Factory {
    let mut object = core::ptr::null_mut();
    // SAFETY: valid GUID pointers and out slot.
    let hr = unsafe {
        com::get_class_object(&CLSID, &iid_class_factory(), &mut object, move || factory)
    };
    assert_eq!(hr, HRESULT(0), "get_class_object");
    assert!(!object.is_null());
    Factory(object)
}

/// A driver backed by `fake`, created through the real class factory.
pub fn driver_with(fake: &Fake) -> Driver {
    let factory = factory_with(fake);
    let driver = factory.create_driver();
    assert_eq!(factory.release(), 0);
    driver
}

// ---------------------------------------------------------------------------
// Scripted broker.

/// Actions queued per opcode; a queued action overrides the well-behaved
/// default answer of [`broker_handler`] once.
#[derive(Clone, Default)]
pub struct Script(Arc<Mutex<HashMap<u16, VecDeque<Action>>>>);

impl Script {
    pub fn push(&self, opcode: u16, action: Action) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(opcode)
            .or_default()
            .push_back(action);
    }

    fn pop(&self, opcode: u16) -> Option<Action> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get_mut(&opcode)
            .and_then(VecDeque::pop_front)
    }
}

/// QueryDeviceState flags the default broker reports: ready, actuators on.
pub const BROKER_DEVICE_FLAGS: u32 = DeviceStateFlags::READY
    .union(DeviceStateFlags::ACTUATORS_ENABLED)
    .bits();

/// A broker that accepts everything: UpsertEffect allocates handles from 1
/// (one counter across connections, like the legacy engine), effects report
/// `Playing`, the device is ready with actuators on and one effect.
pub fn broker_handler(script: Script) -> impl FnMut(&RecordedRequest) -> Action + Send + 'static {
    let mut next_handle = 1u32;
    move |request| {
        if let Some(action) = script.pop(request.header.opcode) {
            return action;
        }
        match request.header.opcode {
            opcode::UPSERT_EFFECT => {
                let requested = request
                    .payload
                    .get(0..4)
                    .map_or(0, |b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]));
                let handle = if requested == 0 {
                    next_handle += 1;
                    next_handle - 1
                } else {
                    requested
                };
                Action::ok(handle.to_le_bytes().to_vec())
            }
            opcode::QUERY_EFFECT_STATUS => {
                Action::ok(vec![EffectPlaybackState::Playing as u8, 0, 0, 0])
            }
            opcode::QUERY_DEVICE_STATE => {
                let mut payload = BROKER_DEVICE_FLAGS.to_le_bytes().to_vec();
                payload.extend_from_slice(&1u32.to_le_bytes());
                Action::ok(payload)
            }
            _ => Action::ok_empty(),
        }
    }
}

/// A provider-pipe broker on `instance` (or a fresh unique one).
pub fn start_broker(instance: Option<InstanceName>) -> (ScriptedServer, Script) {
    let script = Script::default();
    let mut builder = ScriptedServer::builder(Role::Provider);
    if let Some(instance) = instance {
        builder = builder.instance(instance);
    }
    let server = builder
        .start(broker_handler(script.clone()))
        .expect("scripted broker");
    (server, script)
}

/// Opcodes of the requests recorded on `connection`, in order.
pub fn opcodes(requests: &[RecordedRequest], connection: u32) -> Vec<u16> {
    requests
        .iter()
        .filter(|r| r.connection == connection)
        .map(|r| r.header.opcode)
        .collect()
}

// ---------------------------------------------------------------------------
// Effects.

/// The constant effect the legacy identity and ABI tests download.
pub struct ConstantEffect {
    // Never read: these keep the storage `effect` points into alive.
    #[allow(dead_code)]
    pub axis: Box<u32>,
    #[allow(dead_code)]
    pub direction: Box<i32>,
    pub force: Box<windows::Win32::Devices::HumanInterfaceDevice::DICONSTANTFORCE>,
    pub effect: DIEFFECT,
}

impl ConstantEffect {
    pub fn new(magnitude: i32, direction: i32) -> Self {
        use windows::Win32::Devices::HumanInterfaceDevice::{
            DICONSTANTFORCE, DIEB_NOTRIGGER, DIEFF_CARTESIAN, DIEFF_OBJECTIDS,
        };
        let mut axis = Box::new(0x0000_0003u32); // DIDFT_ABSAXIS | DIDFT_MAKEINSTANCE(0)
        let mut direction = Box::new(direction);
        let mut force = Box::new(DICONSTANTFORCE {
            lMagnitude: magnitude,
        });
        let effect = DIEFFECT {
            dwSize: size_of::<DIEFFECT>() as u32,
            dwFlags: DIEFF_OBJECTIDS | DIEFF_CARTESIAN,
            dwDuration: 250_000,
            dwSamplePeriod: 0,
            dwGain: 10_000,
            dwTriggerButton: DIEB_NOTRIGGER,
            dwTriggerRepeatInterval: 0,
            cAxes: 1,
            rgdwAxes: &mut *axis,
            rglDirection: &mut *direction,
            lpEnvelope: core::ptr::null_mut(),
            cbTypeSpecificParams: size_of::<DICONSTANTFORCE>() as u32,
            lpvTypeSpecificParams: (&raw mut *force).cast(),
            dwStartDelay: 0,
        };
        Self {
            axis,
            direction,
            force,
            effect,
        }
    }
}

// ---------------------------------------------------------------------------
// Guard pages.

const PAGE: usize = 4096;
/// Read/write bytes before the guard page (room for 4096 custom samples).
const DATA: usize = 8 * PAGE;

/// Read/write pages followed by an inaccessible guard page. Data placed with
/// [`GuardedPage::place`] ends exactly at the boundary, so reading even one
/// byte past it faults and kills the test process.
pub struct GuardedPage {
    base: *mut u8,
}

impl GuardedPage {
    pub fn new() -> Self {
        // SAFETY: plain reservation and commit of fresh memory.
        let base =
            unsafe { VirtualAlloc(None, DATA + PAGE, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE) }
                .cast::<u8>();
        assert!(!base.is_null(), "VirtualAlloc");
        let mut old = PAGE_PROTECTION_FLAGS(0);
        // SAFETY: the guard page is part of the allocation above.
        unsafe { VirtualProtect(base.add(DATA).cast(), PAGE, PAGE_NOACCESS, &mut old) }
            .expect("VirtualProtect");
        Self { base }
    }

    /// Copies `bytes` so that they end at the guard page; returns their address.
    pub fn place_bytes(&mut self, bytes: &[u8]) -> *mut u8 {
        assert!(bytes.len() <= DATA);
        // SAFETY: the destination range lies inside the read/write page.
        unsafe {
            let destination = self.base.add(DATA - bytes.len());
            core::ptr::copy_nonoverlapping(bytes.as_ptr(), destination, bytes.len());
            destination
        }
    }

    /// Copies `value` so that it ends at the guard page.
    pub fn place<T: Copy>(&mut self, value: &T) -> *mut T {
        // SAFETY: viewing a `Copy` value's bytes is fine for these POD types.
        let bytes = unsafe {
            core::slice::from_raw_parts((value as *const T).cast::<u8>(), size_of::<T>())
        };
        self.place_bytes(bytes).cast()
    }

    /// Copies a slice so that it ends at the guard page.
    pub fn place_slice<T: Copy>(&mut self, values: &[T]) -> *mut T {
        // SAFETY: as above.
        let bytes = unsafe {
            core::slice::from_raw_parts(values.as_ptr().cast::<u8>(), size_of_val(values))
        };
        self.place_bytes(bytes).cast()
    }
}

impl Drop for GuardedPage {
    fn drop(&mut self) {
        // SAFETY: releasing the whole allocation made in `new`.
        let _ = unsafe { VirtualFree(self.base.cast(), 0, MEM_RELEASE) };
    }
}

/// A pointer value that faults if dereferenced.
pub fn poison<T>() -> *mut T {
    core::ptr::without_provenance_mut(1)
}
