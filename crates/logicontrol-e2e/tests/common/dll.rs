// SPDX-License-Identifier: MIT
// Adapted from DFGT Control commit 426d7007a1d40e4d2de5c5873959620f9066ec1c
// (via native/tests/ComAbiSmoke.cpp and the loader smoke test, now
// crates/logicontrol-e2e/tests/loader.rs).

//! The provider DLL as DirectInput sees it: `LoadLibraryW`, the two exports
//! resolved with `GetProcAddress`, a class factory from `DllGetClassObject`,
//! an `IDirectInputEffectDriver` from `IClassFactory::CreateInstance`, and
//! every driver method called through the real vtable with real DirectInput
//! structures.
//!
//! # Which DLL
//!
//! `logicontrol-ffb` is a dev-dependency of this crate, so cargo builds its
//! `cdylib` for the same target and profile as the test binary before the
//! test is compiled. Cargo puts it under the profile directory
//! (`<profile>/build/logicontrol-ffb/<hash>/out/`, or `<profile>/deps/` with
//! the older layout). [`locate_dll`] walks up from the test executable to
//! the profile directory, takes the newest candidate, and then proves it is
//! fresh: it must be newer than every source file of the crates linked into
//! the DLL. Set `LOGICONTROL_FFB_DLL` to override.

use super::effects::Effect;
use core::ffi::c_void;
use logicontrol_ffb::pipe::HEARTBEAT_THREAD_NAME;
use std::path::{Path, PathBuf};
use std::time::SystemTime;
use windows::Win32::Devices::HumanInterfaceDevice::{
    DIDEVICESTATE, DIDRIVERVERSIONS, DIEFFECT, DIEP_ALLPARAMS, DIHIDFFINITINFO,
    IDirectInputEffectDriver, IDirectInputEffectDriver_Vtbl,
};
use windows::Win32::Foundation::{CloseHandle, FreeLibrary, HANDLE, HLOCAL, HMODULE, LocalFree};
use windows::Win32::System::Com::{IClassFactory, IClassFactory_Vtbl};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::Win32::System::Threading::{
    GetCurrentProcessId, GetThreadDescription, OpenThread, ResumeThread, SuspendThread,
    THREAD_QUERY_LIMITED_INFORMATION, THREAD_SUSPEND_RESUME,
};
use windows::core::{BOOL, GUID, HRESULT, HSTRING, Interface, PCSTR, PWSTR, s};

/// The provider's CLSID.
pub const CLSID: GUID = GUID::from_u128(0x32fc17a4_0050_419a_bb41_59b228b5cff4);

pub const S_OK: HRESULT = HRESULT(0);
pub const S_FALSE: HRESULT = HRESULT(1);
pub const E_FAIL: HRESULT = HRESULT(0x8000_4005_u32 as i32);
pub const E_INVALIDARG: HRESULT = HRESULT(0x8007_0057_u32 as i32);
pub const DIERR_INVALIDPARAM: HRESULT = HRESULT(0x8007_0057_u32 as i32);
pub const DIERR_UNSUPPORTED: HRESULT = HRESULT(0x8000_4001_u32 as i32);
pub const DIERR_DEVICEFULL: HRESULT = HRESULT(0x8004_0201_u32 as i32);
pub const DIERR_OTHERAPPHASPRIO: HRESULT = HRESULT(0x8007_0005_u32 as i32);
pub const DIERR_INPUTLOST: HRESULT = HRESULT(0x8007_001E_u32 as i32);
pub const DIERR_NOTDOWNLOADED: HRESULT = HRESULT(0x8004_0203_u32 as i32);
pub const DIERR_NOTINITIALIZED: HRESULT = HRESULT(0x8007_0015_u32 as i32);

/// DirectInput's joystick ID for the wheel in these tests.
pub const EXTERNAL_ID: u32 = 1;
/// `DIEGES_PLAYING`.
pub const DIEGES_PLAYING: u32 = 1;

type GetClassObjectFn =
    unsafe extern "system" fn(*const GUID, *const GUID, *mut *mut c_void) -> HRESULT;
type CanUnloadNowFn = unsafe extern "system" fn() -> HRESULT;

fn modified(path: &Path) -> SystemTime {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .unwrap_or(SystemTime::UNIX_EPOCH)
}

/// The newest modification time of any file under `dir` (recursively).
fn newest_source(dir: &Path) -> SystemTime {
    let mut newest = SystemTime::UNIX_EPOCH;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else {
                newest = newest.max(modified(&path));
            }
        }
    }
    newest
}

/// Finds the provider DLL cargo built for this test binary's target and
/// profile, and checks that it is not stale (see the module documentation).
pub fn locate_dll() -> PathBuf {
    if let Some(path) = std::env::var_os("LOGICONTROL_FFB_DLL") {
        return PathBuf::from(path);
    }
    let exe = std::env::current_exe().expect("current_exe");
    let mut found = None;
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
            found = Some(newest);
            break;
        }
    }
    let path =
        found.unwrap_or_else(|| panic!("logicontrol_ffb.dll not found near {}", exe.display()));
    // Freshness: the DLL must be newer than every source file of the crates
    // it links (the cdylib is rebuilt by cargo whenever one changes).
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let built = modified(&path);
    for linked in [
        "logicontrol-ffb",
        "logicontrol-ipc",
        "logicontrol-protocol",
        "logicontrol-common",
    ] {
        let newest = newest_source(&crates.join(linked).join("src"));
        assert!(
            built >= newest,
            "{} is older than the sources of {linked}: stale build artifact",
            path.display()
        );
    }
    path
}

/// What a loaded PE image's headers and export directory say.
struct Exports {
    /// `IMAGE_FILE_HEADER.Machine`.
    machine: u16,
    /// `IMAGE_EXPORT_DIRECTORY.NumberOfFunctions`.
    functions: u32,
    /// Every exported name, in the directory's (sorted) order.
    names: Vec<String>,
}

/// Reads the loaded image's export directory: the machine type and every
/// exported name.
///
/// # Safety
///
/// `module` must be a loaded PE image.
unsafe fn exports(module: HMODULE) -> Exports {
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
        Exports {
            machine,
            functions,
            names,
        }
    }
}

/// # Safety
///
/// `this` must be a live COM pointer with vtable layout `V`.
unsafe fn vtbl<'a, V>(this: *mut c_void) -> &'a V {
    // SAFETY: caller contract.
    unsafe { &**this.cast::<*const V>() }
}

/// The loaded provider DLL.
pub struct Dll {
    module: HMODULE,
    get_class_object: GetClassObjectFn,
    can_unload_now: CanUnloadNowFn,
    pub path: PathBuf,
    unloaded: bool,
}

impl Dll {
    /// Loads the DLL built for this target (see [`locate_dll`]) and checks
    /// that its architecture is the test's and that it exports exactly
    /// `DllCanUnloadNow` and `DllGetClassObject`, under their plain names.
    pub fn load() -> Self {
        let path = locate_dll();
        let wide = HSTRING::from(path.as_os_str());
        // SAFETY: loading our own DLL; it runs no code at load time.
        let module = unsafe { LoadLibraryW(&wide) }.expect("LoadLibraryW");
        // SAFETY: `module` is loaded.
        let exports = unsafe { exports(module) };
        let expected = if cfg!(target_pointer_width = "64") {
            0x8664
        } else {
            0x014C
        };
        assert_eq!(
            exports.machine, expected,
            "DLL architecture differs from the test's"
        );
        assert_eq!(exports.functions, 2);
        assert_eq!(exports.names, ["DllCanUnloadNow", "DllGetClassObject"]);
        // SAFETY: valid module and NUL-terminated names.
        unsafe {
            assert!(GetProcAddress(module, s!("_DllGetClassObject@12")).is_none());
            assert!(GetProcAddress(module, s!("DllMain")).is_none());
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
            path,
            unloaded: false,
        }
    }

    pub fn can_unload_now(&self) -> HRESULT {
        // SAFETY: the DLL is loaded; the export takes no arguments.
        unsafe { (self.can_unload_now)() }
    }

    /// A new effect driver, created the way DirectInput creates one: class
    /// factory (with a `LockServer` round trip), `CreateInstance`, factory
    /// released, `GetVersions`.
    pub fn game(&self) -> Game<'_> {
        // SAFETY: every call goes through the DLL's own exports and vtables
        // with valid arguments; pointers outlive the calls.
        let driver = unsafe {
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
            let d = vtbl::<IDirectInputEffectDriver_Vtbl>(driver);
            let mut versions = DIDRIVERVERSIONS {
                dwSize: size_of::<DIDRIVERVERSIONS>() as u32,
                ..Default::default()
            };
            assert_eq!((d.GetVersions)(driver, &mut versions), S_OK);
            assert_eq!(versions.dwFirmwareRevision, 0x1322);
            assert_eq!(versions.dwFFDriverVersion, 0x0002_0000);
            driver
        };
        assert_eq!(
            self.can_unload_now(),
            S_FALSE,
            "a live driver holds the DLL"
        );
        Game {
            _dll: self,
            driver,
            released: false,
        }
    }

    /// Checks `DllCanUnloadNow == S_OK`, that no heartbeat thread of the DLL
    /// is left, and unloads with `FreeLibrary`.
    pub fn unload(mut self) {
        assert_eq!(
            self.can_unload_now(),
            S_OK,
            "an object of the DLL is still alive"
        );
        assert_eq!(
            heartbeat_threads(),
            0,
            "a heartbeat thread outlived its driver"
        );
        self.unloaded = true;
        // SAFETY: no object of the DLL is alive and nothing references it.
        unsafe { FreeLibrary(self.module) }.expect("FreeLibrary");
    }
}

impl Drop for Dll {
    fn drop(&mut self) {
        // A failed test may leave a driver behind; never free a DLL whose
        // code may still run.
        if !self.unloaded && self.can_unload_now() == S_OK {
            // SAFETY: as in `unload`: nothing of the DLL is alive.
            let _ = unsafe { FreeLibrary(self.module) };
        }
    }
}

/// One game's effect driver (`IDirectInputEffectDriver`, one reference).
///
/// Methods call the vtable directly and return the raw HRESULT, so every
/// result the game would see is asserted exactly.
pub struct Game<'a> {
    _dll: &'a Dll,
    driver: *mut c_void,
    released: bool,
}

impl Game<'_> {
    fn vtbl(&self) -> &IDirectInputEffectDriver_Vtbl {
        // SAFETY: we hold a reference to a live driver.
        unsafe { vtbl(self.driver) }
    }

    /// `DeviceID(begin = 1)` with a well-formed init block for `path`.
    pub fn bind(&self, path: &str) -> HRESULT {
        let mut wide: Vec<u16> = path.encode_utf16().chain(Some(0)).collect();
        let mut init = DIHIDFFINITINFO {
            dwSize: size_of::<DIHIDFFINITINFO>() as u32,
            pwszDeviceInterface: PWSTR(wide.as_mut_ptr()),
            GuidInstance: GUID::zeroed(),
        };
        // SAFETY: live driver; `init` and `wide` outlive the call.
        unsafe {
            (self.vtbl().DeviceID)(
                self.driver,
                0x0800,
                EXTERNAL_ID,
                1,
                0,
                (&raw mut init).cast(),
            )
        }
    }

    /// `DeviceID(begin = 0)`: DirectInput releasing the device.
    pub fn unbind(&self) -> HRESULT {
        // SAFETY: live driver; a null init block is allowed with begin = 0.
        unsafe {
            (self.vtbl().DeviceID)(
                self.driver,
                0x0800,
                EXTERNAL_ID,
                0,
                0,
                core::ptr::null_mut(),
            )
        }
    }

    /// `DownloadEffect` with a raw `DIEFFECT` (possibly malformed on purpose).
    pub fn download_raw(
        &self,
        effect_id: u32,
        handle: &mut u32,
        effect: *mut DIEFFECT,
        flags: u32,
    ) -> HRESULT {
        // SAFETY: live driver; the effect pointer is supplied by the test and
        // points at storage that outlives the call.
        unsafe {
            (self.vtbl().DownloadEffect)(self.driver, EXTERNAL_ID, effect_id, handle, effect, flags)
        }
    }

    /// `DownloadEffect(effect, flags)` into `handle` (0 creates).
    pub fn download(&self, effect: &mut Effect, handle: &mut u32, flags: u32) -> HRESULT {
        let id = effect.effect_id();
        let mut raw = effect.raw();
        self.download_raw(id, handle, &mut raw, flags)
    }

    /// Downloads a new effect with every parameter; returns its handle.
    pub fn create(&self, effect: &mut Effect) -> Result<u32, HRESULT> {
        let mut handle = 0;
        let hr = self.download(effect, &mut handle, DIEP_ALLPARAMS);
        if hr == S_OK { Ok(handle) } else { Err(hr) }
    }

    /// `StartEffect(handle, mode, iterations)`.
    pub fn start_mode(&self, handle: u32, mode: u32, iterations: u32) -> HRESULT {
        // SAFETY: live driver.
        unsafe { (self.vtbl().StartEffect)(self.driver, EXTERNAL_ID, handle, mode, iterations) }
    }

    /// `StartEffect(handle, 0, 1)`.
    pub fn start(&self, handle: u32) -> HRESULT {
        self.start_mode(handle, 0, 1)
    }

    pub fn stop(&self, handle: u32) -> HRESULT {
        // SAFETY: live driver.
        unsafe { (self.vtbl().StopEffect)(self.driver, EXTERNAL_ID, handle) }
    }

    pub fn destroy(&self, handle: u32) -> HRESULT {
        // SAFETY: live driver.
        unsafe { (self.vtbl().DestroyEffect)(self.driver, EXTERNAL_ID, handle) }
    }

    pub fn set_gain(&self, gain: u32) -> HRESULT {
        // SAFETY: live driver.
        unsafe { (self.vtbl().SetGain)(self.driver, EXTERNAL_ID, gain) }
    }

    /// `SendForceFeedbackCommand(DISFFC_*)`.
    pub fn command(&self, command: u32) -> HRESULT {
        // SAFETY: live driver.
        unsafe { (self.vtbl().SendForceFeedbackCommand)(self.driver, EXTERNAL_ID, command) }
    }

    /// `GetEffectStatus`: the `DIEGES_*` flags.
    pub fn status(&self, handle: u32) -> Result<u32, HRESULT> {
        let mut status = 0xDEAD_BEEF;
        // SAFETY: live driver; `status` outlives the call.
        let hr =
            unsafe { (self.vtbl().GetEffectStatus)(self.driver, EXTERNAL_ID, handle, &mut status) };
        if hr == S_OK { Ok(status) } else { Err(hr) }
    }

    /// `GetForceFeedbackState`.
    pub fn state(&self) -> Result<DIDEVICESTATE, HRESULT> {
        let mut state = DIDEVICESTATE {
            dwSize: size_of::<DIDEVICESTATE>() as u32,
            dwState: 0xDEAD,
            dwLoad: 0xBEEF,
        };
        // SAFETY: live driver; `state` outlives the call.
        let hr =
            unsafe { (self.vtbl().GetForceFeedbackState)(self.driver, EXTERNAL_ID, &mut state) };
        if hr == S_OK { Ok(state) } else { Err(hr) }
    }

    /// `Escape` (never supported).
    pub fn escape(&self) -> HRESULT {
        // SAFETY: live driver; the provider never reads the escape block.
        unsafe { (self.vtbl().Escape)(self.driver, EXTERNAL_ID, 1, core::ptr::null_mut()) }
    }

    /// The final `Release`; returns the remaining reference count (0).
    pub fn release(mut self) -> u32 {
        self.released = true;
        // SAFETY: we own this reference and give it up here.
        unsafe { (self.vtbl().base__.Release)(self.driver) }
    }
}

impl Drop for Game<'_> {
    fn drop(&mut self) {
        if !self.released {
            // SAFETY: we own this reference and give it up here.
            unsafe { (self.vtbl().base__.Release)(self.driver) };
        }
    }
}

/// Thread IDs of every thread of this process (a Toolhelp snapshot).
pub fn process_thread_ids() -> Vec<u32> {
    let mut found = Vec::new();
    // SAFETY: plain Toolhelp enumeration of this process's threads; the
    // snapshot handle is closed here.
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0).expect("snapshot");
        let pid = GetCurrentProcessId();
        let mut entry = THREADENTRY32 {
            dwSize: size_of::<THREADENTRY32>() as u32,
            ..Default::default()
        };
        let mut more = Thread32First(snapshot, &mut entry).is_ok();
        while more {
            if entry.th32OwnerProcessID == pid {
                found.push(entry.th32ThreadID);
            }
            more = Thread32Next(snapshot, &mut entry).is_ok();
        }
        let _ = CloseHandle(snapshot);
    }
    found
}

/// The description (`SetThreadDescription` name) of this process's thread
/// `id`, if it can be read.
fn thread_description(id: u32) -> Option<String> {
    // SAFETY: the thread handle opened here is closed here, and the
    // description buffer is freed with LocalFree as GetThreadDescription
    // documents.
    unsafe {
        let thread = OpenThread(THREAD_QUERY_LIMITED_INFORMATION, false, id).ok()?;
        let name = GetThreadDescription(thread).ok().map(|description| {
            let name = description.to_string().ok();
            let _ = LocalFree(Some(HLOCAL(description.0.cast())));
            name
        });
        let _ = CloseHandle(thread);
        name.flatten()
    }
}

/// Thread IDs of this process's threads named like the DLL's heartbeat thread.
pub fn heartbeat_thread_ids() -> Vec<u32> {
    process_thread_ids()
        .into_iter()
        .filter(|&id| thread_description(id).is_some_and(|name| name == HEARTBEAT_THREAD_NAME))
        .collect()
}

/// Number of live heartbeat threads of the DLL in this process.
pub fn heartbeat_threads() -> usize {
    heartbeat_thread_ids().len()
}

/// A suspended thread, resumed on drop.
///
/// Used to simulate a hung game: the provider DLL's heartbeat thread stops
/// sending without the pipe closing. Suspending a thread that holds a lock
/// another thread needs would deadlock; the heartbeat thread spends almost
/// all its time blocked in a timed wait holding nothing, and touches the
/// process heap for a few microseconds per 100 ms at most, so the window is
/// negligible (and the test's bounded waits would report it rather than hang
/// silently).
pub struct Suspended {
    thread: HANDLE,
    resumed: bool,
}

impl Suspended {
    pub fn thread(id: u32) -> Self {
        // SAFETY: opening a thread of this process by ID; the handle is owned
        // by the returned value and closed on drop.
        let thread = unsafe { OpenThread(THREAD_SUSPEND_RESUME, false, id) }.expect("OpenThread");
        // SAFETY: valid thread handle with THREAD_SUSPEND_RESUME access.
        let count = unsafe { SuspendThread(thread) };
        assert_ne!(count, u32::MAX, "SuspendThread failed");
        Self {
            thread,
            resumed: false,
        }
    }

    pub fn resume(mut self) {
        self.do_resume();
    }

    fn do_resume(&mut self) {
        if !self.resumed {
            self.resumed = true;
            // SAFETY: valid thread handle suspended by `thread`.
            let _ = unsafe { ResumeThread(self.thread) };
        }
    }
}

impl Drop for Suspended {
    fn drop(&mut self) {
        self.do_resume();
        // SAFETY: closing the handle opened in `thread`.
        let _ = unsafe { CloseHandle(self.thread) };
    }
}
