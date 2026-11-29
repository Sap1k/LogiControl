// SPDX-License-Identifier: MIT
// Adapted from DFGT Control commit 426d7007a1d40e4d2de5c5873959620f9066ec1c
// (via native/tests/ComAbiSmoke.cpp).

//! Loader smoke test: loads the built `logicontrol_ffb.dll` for the current
//! target with `LoadLibraryW`, checks that it exports exactly
//! `DllCanUnloadNow` and `DllGetClassObject` under their plain names, resolves
//! them with `GetProcAddress`, creates the effect driver through the real
//! exported entry point, runs a short lifecycle, releases everything, checks
//! `DllCanUnloadNow`, and unloads:
//!
//! - 100 times with no broker (every broker call is `DIERR_INPUTLOST`, fast);
//! - 50 times against a scripted broker on a unique `LOGICONTROL_IPC_INSTANCE`
//!   (download, start, stop and destroy a constant force), checking after
//!   every unload that no heartbeat thread of the DLL is left in the process.
//!
//! Everything runs in one test function because the DLL reads the instance
//! from the process environment, which is shared by every test in a binary.
//!
//! Locating the DLL: cargo builds the library target (crate types `cdylib` +
//! `rlib`) before this integration test, for the same target and profile. The
//! test walks up from its own executable to the profile directory and takes the
//! newest `logicontrol_ffb.dll` among `<profile>/build/logicontrol-ffb/*/out/`
//! (cargo's per-unit build directory, refreshed on every build),
//! `<profile>/deps/` (older cargo layout) and `<profile>/` (the uplifted copy,
//! which `cargo test` does not refresh). Set `LOGICONTROL_FFB_DLL` to override.
//!
//! Never touches the registry, DirectInput, any device or the production pipe.

mod common;

use common::{ScriptedServer, opcodes, start_broker};
use core::ffi::c_void;
use logicontrol_ffb::pipe::HEARTBEAT_THREAD_NAME;
use logicontrol_ipc::INSTANCE_ENV_VAR;
use logicontrol_ipc::testing::unique_instance;
use logicontrol_protocol::ipc::opcode;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};
use windows::Win32::Devices::HumanInterfaceDevice::{
    DICONSTANTFORCE, DIDRIVERVERSIONS, DIEFF_CARTESIAN, DIEFF_OBJECTIDS, DIEFFECT, DIEP_ALLPARAMS,
    DIEP_NODOWNLOAD, DIHIDFFINITINFO, DIPERIODIC, DISFFC_STOPALL, IDirectInputEffectDriver,
    IDirectInputEffectDriver_Vtbl,
};
use windows::Win32::Foundation::{CloseHandle, FreeLibrary, HLOCAL, HMODULE, LocalFree};
use windows::Win32::System::Com::{IClassFactory, IClassFactory_Vtbl};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::Win32::System::Threading::{
    GetCurrentProcessId, GetThreadDescription, OpenThread, THREAD_QUERY_LIMITED_INFORMATION,
};
use windows::core::{BOOL, GUID, HRESULT, HSTRING, Interface, PCSTR, PWSTR, s};

const CLSID: GUID = GUID::from_u128(0x32fc17a4_0050_419a_bb41_59b228b5cff4);
const S_OK: HRESULT = HRESULT(0);
const S_FALSE: HRESULT = HRESULT(1);
const DIERR_INPUTLOST: HRESULT = HRESULT(0x8007_001E_u32 as i32);
const DIERR_INVALIDPARAM: HRESULT = HRESULT(0x8007_0057_u32 as i32);
const DIERR_UNSUPPORTED: HRESULT = HRESULT(0x8000_4001_u32 as i32);
/// The native-mode interface paths of the four supported wheels (Driving Force
/// GT, G27, G25, Driving Force Pro), as the legacy smoke tests named them.
const NATIVE_PATHS: [&str; 4] = [
    r"\\?\hid#vid_046d&pid_c29a#lazy-open-test",
    r"\\?\hid#vid_046d&pid_c29b#lazy-open-test",
    r"\\?\hid#vid_046d&pid_c299#lazy-open-test",
    r"\\?\hid#vid_046d&pid_c298#lazy-open-test",
];

type GetClassObjectFn =
    unsafe extern "system" fn(*const GUID, *const GUID, *mut *mut c_void) -> HRESULT;
type CanUnloadNowFn = unsafe extern "system" fn() -> HRESULT;

fn modified(path: &Path) -> SystemTime {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .unwrap_or(SystemTime::UNIX_EPOCH)
}

fn locate_dll() -> PathBuf {
    if let Some(path) = std::env::var_os("LOGICONTROL_FFB_DLL") {
        return PathBuf::from(path);
    }
    let exe = std::env::current_exe().expect("current_exe");
    for dir in exe.ancestors().skip(1).take(6) {
        let mut candidates = vec![
            dir.join("deps").join("logicontrol_ffb.dll"),
            dir.join("logicontrol_ffb.dll"),
        ];
        if let Ok(units) = std::fs::read_dir(dir.join("build").join("logicontrol-ffb")) {
            for unit in units.flatten() {
                candidates.push(unit.path().join("out").join("logicontrol_ffb.dll"));
            }
        }
        if let Some(newest) = candidates
            .into_iter()
            .filter(|p| p.is_file())
            .max_by_key(|p| modified(p))
        {
            return newest;
        }
    }
    panic!("logicontrol_ffb.dll not found near {}", exe.display());
}

/// Reads the loaded image's export directory: the machine type and every
/// exported name.
///
/// # Safety
///
/// `module` must be a loaded PE image.
unsafe fn exports(module: HMODULE) -> (u16, u32, Vec<String>) {
    let base = module.0 as *const u8;
    // SAFETY: reading the headers and export directory of a mapped image,
    // using offsets from the PE/COFF specification.
    unsafe {
        let read16 = |offset: usize| base.add(offset).cast::<u16>().read_unaligned();
        let read32 = |offset: usize| base.add(offset).cast::<u32>().read_unaligned();
        let nt = read32(0x3C) as usize;
        assert_eq!(read32(nt), 0x0000_4550, "PE signature");
        let machine = read16(nt + 4);
        let optional = nt + 24;
        let directories = match read16(optional) {
            0x10B => optional + 96,
            0x20B => optional + 112,
            other => panic!("optional header magic {other:#x}"),
        };
        let export_rva = read32(directories) as usize;
        assert_ne!(export_rva, 0, "no export directory");
        let functions = read32(export_rva + 20);
        let count = read32(export_rva + 24) as usize;
        let names_rva = read32(export_rva + 32) as usize;
        let names = (0..count)
            .map(|i| {
                let name = base.add(read32(names_rva + 4 * i) as usize);
                PCSTR(name).to_string().expect("ASCII export name")
            })
            .collect();
        (machine, functions, names)
    }
}

/// # Safety
///
/// `this` must be a live COM pointer with vtable layout `V`.
unsafe fn vtbl<'a, V>(this: *mut c_void) -> &'a V {
    // SAFETY: caller contract.
    unsafe { &**this.cast::<*const V>() }
}

/// The DLL, loaded, with its two exports resolved.
struct Loaded {
    module: HMODULE,
    get_class_object: GetClassObjectFn,
    can_unload_now: CanUnloadNowFn,
}

impl Loaded {
    fn load(path: &HSTRING, check_exports: bool) -> Self {
        // SAFETY: loading our own DLL; it runs no code at load time.
        let module = unsafe { LoadLibraryW(path) }.expect("LoadLibraryW");
        if check_exports {
            // SAFETY: `module` is loaded.
            let (machine, functions, names) = unsafe { exports(module) };
            let expected_machine = if cfg!(target_pointer_width = "64") {
                0x8664
            } else {
                0x014C
            };
            assert_eq!(machine, expected_machine, "DLL architecture");
            assert_eq!(functions, 2);
            assert_eq!(names, ["DllCanUnloadNow", "DllGetClassObject"]);
            // SAFETY: valid module and NUL-terminated names.
            unsafe {
                assert!(GetProcAddress(module, s!("_DllGetClassObject@12")).is_none());
                assert!(GetProcAddress(module, s!("DllMain")).is_none());
            }
        }
        // SAFETY: valid module; the signatures are the documented COM exports.
        let (get_class_object, can_unload_now) = unsafe {
            let get =
                GetProcAddress(module, s!("DllGetClassObject")).expect("DllGetClassObject export");
            let can =
                GetProcAddress(module, s!("DllCanUnloadNow")).expect("DllCanUnloadNow export");
            (
                core::mem::transmute::<unsafe extern "system" fn() -> isize, GetClassObjectFn>(get),
                core::mem::transmute::<unsafe extern "system" fn() -> isize, CanUnloadNowFn>(can),
            )
        };
        Self {
            module,
            get_class_object,
            can_unload_now,
        }
    }

    fn can_unload_now(&self) -> HRESULT {
        // SAFETY: the DLL is loaded; the export takes no arguments.
        unsafe { (self.can_unload_now)() }
    }

    /// Class factory (with a LockServer round trip) and one effect driver.
    fn create_driver(&self) -> *mut c_void {
        // SAFETY: every call goes through the DLL's own exports and vtables
        // with valid arguments; pointers outlive the calls.
        unsafe {
            assert_eq!(self.can_unload_now(), S_OK);
            let mut factory = core::ptr::null_mut();
            assert_eq!(
                (self.get_class_object)(&CLSID, &IClassFactory::IID, &mut factory),
                S_OK
            );
            assert!(!factory.is_null());
            // A live class factory holds the DLL.
            assert_eq!(self.can_unload_now(), S_FALSE);
            let factory_vtbl = vtbl::<IClassFactory_Vtbl>(factory);
            assert_eq!((factory_vtbl.LockServer)(factory, BOOL::from(true)), S_OK);
            assert_eq!(self.can_unload_now(), S_FALSE);
            assert_eq!((factory_vtbl.LockServer)(factory, BOOL::from(false)), S_OK);

            let mut driver = core::ptr::null_mut();
            let hr = (factory_vtbl.CreateInstance)(
                factory,
                core::ptr::null_mut(),
                &IDirectInputEffectDriver::IID,
                &mut driver,
            );
            assert_eq!(hr, S_OK);
            assert_eq!((factory_vtbl.base__.Release)(factory), 0);
            assert!(!driver.is_null());
            assert_eq!(self.can_unload_now(), S_FALSE);

            let d = vtbl::<IDirectInputEffectDriver_Vtbl>(driver);
            let mut versions = DIDRIVERVERSIONS {
                dwSize: size_of::<DIDRIVERVERSIONS>() as u32,
                ..Default::default()
            };
            assert_eq!((d.GetVersions)(driver, &mut versions), S_OK);
            assert_eq!(versions.dwFirmwareRevision, 0x1322);
            assert_eq!(versions.dwFFDriverVersion, 0x0002_0000);
            driver
        }
    }

    /// Releases the driver, checks `DllCanUnloadNow` and unloads.
    fn release_and_unload(self, driver: *mut c_void) {
        // SAFETY: `driver` is a live driver holding exactly one reference.
        unsafe {
            let d = vtbl::<IDirectInputEffectDriver_Vtbl>(driver);
            assert_eq!((d.base__.Release)(driver), 0);
        }
        assert_eq!(self.can_unload_now(), S_OK);
        // SAFETY: no object of the DLL is alive and nothing references it.
        unsafe { FreeLibrary(self.module) }.expect("FreeLibrary");
    }
}

/// `DeviceID(begin = 1)` for `path`.
fn bind(driver: *mut c_void, path: &str) {
    let mut wide: Vec<u16> = path.encode_utf16().chain(Some(0)).collect();
    let mut init = DIHIDFFINITINFO {
        dwSize: size_of::<DIHIDFFINITINFO>() as u32,
        pwszDeviceInterface: PWSTR(wide.as_mut_ptr()),
        GuidInstance: GUID::zeroed(),
    };
    // SAFETY: live driver; `init` and `wide` outlive the call.
    let hr = unsafe {
        let d = vtbl::<IDirectInputEffectDriver_Vtbl>(driver);
        (d.DeviceID)(driver, 0x0800, 1, 1, 0, (&raw mut init).cast())
    };
    assert_eq!(hr, S_OK);
}

/// `DeviceID(begin = 0)`.
fn unbind(driver: *mut c_void) {
    // SAFETY: live driver; a null init block is allowed with begin = 0.
    let hr = unsafe {
        let d = vtbl::<IDirectInputEffectDriver_Vtbl>(driver);
        (d.DeviceID)(driver, 0x0800, 1, 0, 0, core::ptr::null_mut())
    };
    assert_eq!(hr, S_OK);
}

/// Storage for a constant-force `DIEFFECT` whose pointers stay valid.
struct ConstantForce {
    axis: u32,
    direction: i32,
    force: DICONSTANTFORCE,
    periodic: DIPERIODIC,
}

impl ConstantForce {
    fn new() -> Box<Self> {
        Box::new(Self {
            axis: 3,
            direction: 1,
            force: DICONSTANTFORCE { lMagnitude: 500 },
            periodic: DIPERIODIC {
                dwMagnitude: 500,
                lOffset: 0,
                dwPhase: 0,
                dwPeriod: 0,
            },
        })
    }

    fn effect(&mut self) -> DIEFFECT {
        DIEFFECT {
            dwSize: size_of::<DIEFFECT>() as u32,
            dwFlags: DIEFF_OBJECTIDS | DIEFF_CARTESIAN,
            dwDuration: 250_000,
            dwGain: 10_000,
            cAxes: 1,
            rgdwAxes: &mut self.axis,
            rglDirection: &mut self.direction,
            cbTypeSpecificParams: size_of::<DICONSTANTFORCE>() as u32,
            lpvTypeSpecificParams: (&raw mut self.force).cast(),
            ..Default::default()
        }
    }

    /// The same effect with an invalid periodic block (period 0).
    fn invalid_periodic(&mut self) -> DIEFFECT {
        DIEFFECT {
            cbTypeSpecificParams: size_of::<DIPERIODIC>() as u32,
            lpvTypeSpecificParams: (&raw mut self.periodic).cast(),
            ..self.effect()
        }
    }
}

/// The lifecycle with no broker: everything that needs it is
/// `DIERR_INPUTLOST`, exactly as the legacy provider reported when the pipe
/// did not exist; invalid effects are rejected before any connection attempt.
fn no_broker_lifecycle(driver: *mut c_void) {
    bind(driver, NATIVE_PATHS[0]);
    let mut storage = ConstantForce::new();
    let mut effect = storage.effect();
    let mut invalid = storage.invalid_periodic();
    let mut handle = 0;
    // SAFETY: live driver; every pointer outlives its call.
    unsafe {
        let d = vtbl::<IDirectInputEffectDriver_Vtbl>(driver);
        assert_eq!((d.SetGain)(driver, 1, 5000), DIERR_INPUTLOST);
        assert_eq!(
            (d.DownloadEffect)(
                driver,
                1,
                0,
                &mut handle,
                &mut effect,
                DIEP_ALLPARAMS | DIEP_NODOWNLOAD
            ),
            DIERR_INPUTLOST
        );
        assert_eq!(
            (d.DownloadEffect)(driver, 1, 0, &mut handle, &mut effect, DIEP_ALLPARAMS),
            DIERR_INPUTLOST
        );
        assert_eq!(handle, 0);
        assert_eq!(
            (d.DownloadEffect)(
                driver,
                1,
                3,
                &mut handle,
                &mut invalid,
                DIEP_ALLPARAMS | DIEP_NODOWNLOAD
            ),
            DIERR_INVALIDPARAM
        );
        assert_eq!((d.StartEffect)(driver, 1, 1, 0, 1), DIERR_INPUTLOST);
        assert_eq!(
            (d.Escape)(driver, 1, 0, core::ptr::null_mut()),
            DIERR_UNSUPPORTED
        );
        assert_eq!(
            (d.SendForceFeedbackCommand)(driver, 1, DISFFC_STOPALL),
            DIERR_INPUTLOST
        );
    }
    unbind(driver);
}

/// The lifecycle against the scripted broker: bind, download, start, stop
/// and destroy a constant force, checking that the heartbeat thread runs
/// while connected.
fn broker_lifecycle(driver: *mut c_void, path: &str) {
    bind(driver, path);
    let mut storage = ConstantForce::new();
    let mut effect = storage.effect();
    let mut handle = 0;
    // SAFETY: live driver; every pointer outlives its call.
    unsafe {
        let d = vtbl::<IDirectInputEffectDriver_Vtbl>(driver);
        assert_eq!((d.SetGain)(driver, 1, 7500), S_OK);
        assert_eq!(
            (d.DownloadEffect)(driver, 1, 0, &mut handle, &mut effect, DIEP_ALLPARAMS),
            S_OK
        );
        assert_ne!(handle, 0);
        assert_eq!((d.StartEffect)(driver, 1, handle, 0, 1), S_OK);
        let mut status = 0;
        assert_eq!((d.GetEffectStatus)(driver, 1, handle, &mut status), S_OK);
        assert_eq!(status, 1, "DIEGES_PLAYING");
        assert!(
            wait_until(|| heartbeat_threads() == 1),
            "heartbeat thread not found while connected"
        );
        assert_eq!((d.StopEffect)(driver, 1, handle), S_OK);
        assert_eq!((d.DestroyEffect)(driver, 1, handle), S_OK);
    }
}

fn wait_until(mut condition: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if condition() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    condition()
}

/// Threads of this process named like the DLL's heartbeat thread.
fn heartbeat_threads() -> usize {
    // SAFETY: plain Toolhelp enumeration of this process's threads; every
    // handle opened here is closed here, and the description buffer is freed
    // with LocalFree as GetThreadDescription documents.
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0).expect("snapshot");
        let pid = GetCurrentProcessId();
        let mut entry = THREADENTRY32 {
            dwSize: size_of::<THREADENTRY32>() as u32,
            ..Default::default()
        };
        let mut found = 0;
        let mut more = Thread32First(snapshot, &mut entry).is_ok();
        while more {
            if entry.th32OwnerProcessID == pid
                && let Ok(thread) =
                    OpenThread(THREAD_QUERY_LIMITED_INFORMATION, false, entry.th32ThreadID)
            {
                if let Ok(description) = GetThreadDescription(thread) {
                    if description
                        .to_string()
                        .is_ok_and(|name| name == HEARTBEAT_THREAD_NAME)
                    {
                        found += 1;
                    }
                    let _ = LocalFree(Some(HLOCAL(description.0.cast())));
                }
                let _ = CloseHandle(thread);
            }
            more = Thread32Next(snapshot, &mut entry).is_ok();
        }
        let _ = CloseHandle(snapshot);
        found
    }
}

/// Points the DLL at a test instance for the rest of this process.
fn set_instance(value: &str) {
    // SAFETY: this binary runs a single test, and this runs before the
    // scripted server's threads exist; nothing else reads the environment
    // concurrently.
    unsafe { std::env::set_var(INSTANCE_ENV_VAR, value) };
}

#[test]
fn provider_dll_loads_connects_and_unloads_without_leaving_threads() {
    let path = locate_dll();
    eprintln!("loading {}", path.display());
    let path = HSTRING::from(path.as_os_str());
    // Never the production pipe: a unique instance with no server yet.
    let instance = unique_instance();
    set_instance(instance.as_str());
    assert_eq!(heartbeat_threads(), 0);

    // No broker: 100 cycles, each lifecycle well under a second.
    for iteration in 0..100 {
        let dll = Loaded::load(&path, iteration == 0);
        let driver = dll.create_driver();
        let started = Instant::now();
        no_broker_lifecycle(driver);
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_millis(250),
            "no-broker lifecycle took {elapsed:?}"
        );
        dll.release_and_unload(driver);
        assert_eq!(heartbeat_threads(), 0);
    }

    // A broker on the same instance: 50 connected cycles.
    let (server, _script): (ScriptedServer, _) = start_broker(Some(instance));
    const CONNECTED_CYCLES: u32 = 50;
    for iteration in 0..CONNECTED_CYCLES {
        let dll = Loaded::load(&path, false);
        let driver = dll.create_driver();
        let native = NATIVE_PATHS[iteration as usize % NATIVE_PATHS.len()];
        broker_lifecycle(driver, native);
        let released = Instant::now();
        dll.release_and_unload(driver);
        // Release joins the heartbeat promptly (bounded by one request deadline).
        assert!(
            released.elapsed() < Duration::from_millis(600),
            "{:?}",
            released.elapsed()
        );
        // The heartbeat was joined before DllCanUnloadNow could say S_OK.
        assert_eq!(heartbeat_threads(), 0, "heartbeat outlived the DLL");
    }

    assert_eq!(server.connections(), CONNECTED_CYCLES);
    let requests = server.requests();
    for connection in 0..CONNECTED_CYCLES {
        let ops: Vec<u16> = opcodes(&requests, connection)
            .into_iter()
            .filter(|&op| op != opcode::HEARTBEAT)
            .collect();
        assert_eq!(
            ops,
            [
                opcode::HELLO,
                opcode::BIND_DEVICE,
                opcode::SET_GAIN,
                opcode::UPSERT_EFFECT,
                opcode::START_EFFECT,
                opcode::QUERY_EFFECT_STATUS,
                opcode::STOP_EFFECT,
                opcode::DESTROY_EFFECT,
                opcode::GOODBYE,
            ],
            "connection {connection}"
        );
        let bind = requests
            .iter()
            .find(|r| r.connection == connection && r.header.opcode == opcode::BIND_DEVICE)
            .expect("bind");
        let native = NATIVE_PATHS[connection as usize % NATIVE_PATHS.len()];
        assert_eq!(&bind.payload[4..], native.as_bytes());
    }
    server.stop();
    assert_eq!(heartbeat_threads(), 0);
}
