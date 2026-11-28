// SPDX-License-Identifier: MIT
// Adapted from DFGT Control commit 426d7007a1d40e4d2de5c5873959620f9066ec1c
// (via native/tests/ComAbiSmoke.cpp).

//! Loader smoke test: loads the built `logicontrol_ffb.dll` for the current
//! target with `LoadLibraryW`, checks that it exports exactly
//! `DllCanUnloadNow` and `DllGetClassObject` under their plain names, resolves
//! them with `GetProcAddress`, creates the effect driver through the real
//! exported entry point, runs a short lifecycle against the default ("broker
//! not connected") backend, releases everything, checks `DllCanUnloadNow`, and
//! unloads, 100 times.
//!
//! Locating the DLL: cargo builds the library target (crate types `cdylib` +
//! `rlib`) before this integration test, for the same target and profile. The
//! test walks up from its own executable to the profile directory and takes the
//! newest `logicontrol_ffb.dll` among `<profile>/build/logicontrol-ffb/*/out/`
//! (cargo's per-unit build directory, refreshed on every build),
//! `<profile>/deps/` (older cargo layout) and `<profile>/` (the uplifted copy,
//! which `cargo test` does not refresh). Set `LOGICONTROL_FFB_DLL` to override.
//!
//! Never touches the registry, DirectInput or any device.

use core::ffi::c_void;
use std::path::{Path, PathBuf};
use std::time::SystemTime;
use windows::Win32::Devices::HumanInterfaceDevice::{
    DICONSTANTFORCE, DIDRIVERVERSIONS, DIEFF_CARTESIAN, DIEFF_OBJECTIDS, DIEFFECT, DIEP_ALLPARAMS,
    DIEP_NODOWNLOAD, DIHIDFFINITINFO, DIPERIODIC, DISFFC_STOPALL, IDirectInputEffectDriver,
    IDirectInputEffectDriver_Vtbl,
};
use windows::Win32::Foundation::{FreeLibrary, HMODULE};
use windows::Win32::System::Com::{IClassFactory, IClassFactory_Vtbl};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::core::{BOOL, GUID, HRESULT, HSTRING, Interface, PCSTR, PWSTR, s};

const CLSID: GUID = GUID::from_u128(0x32fc17a4_0050_419a_bb41_59b228b5cff4);
const S_OK: HRESULT = HRESULT(0);
const S_FALSE: HRESULT = HRESULT(1);
const DIERR_INPUTLOST: HRESULT = HRESULT(0x8007_001E_u32 as i32);
const DIERR_INVALIDPARAM: HRESULT = HRESULT(0x8007_0057_u32 as i32);
const DIERR_UNSUPPORTED: HRESULT = HRESULT(0x8000_4001_u32 as i32);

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

/// One load / create / lifecycle / release / unload cycle.
fn cycle(path: &HSTRING, check_exports: bool) {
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
        let can = GetProcAddress(module, s!("DllCanUnloadNow")).expect("DllCanUnloadNow export");
        (
            core::mem::transmute::<unsafe extern "system" fn() -> isize, GetClassObjectFn>(get),
            core::mem::transmute::<unsafe extern "system" fn() -> isize, CanUnloadNowFn>(can),
        )
    };

    // SAFETY: every call below goes through the DLL's own exports and vtables
    // with valid arguments; pointers outlive the calls.
    unsafe {
        assert_eq!(can_unload_now(), S_OK);
        let mut factory = core::ptr::null_mut();
        assert_eq!(
            get_class_object(&CLSID, &IClassFactory::IID, &mut factory),
            S_OK
        );
        assert!(!factory.is_null());
        // A live class factory holds the DLL.
        assert_eq!(can_unload_now(), S_FALSE);
        let factory_vtbl = vtbl::<IClassFactory_Vtbl>(factory);
        assert_eq!((factory_vtbl.LockServer)(factory, BOOL::from(true)), S_OK);
        assert_eq!(can_unload_now(), S_FALSE);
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
        assert_eq!(can_unload_now(), S_FALSE);
        let d = vtbl::<IDirectInputEffectDriver_Vtbl>(driver);

        let mut versions = DIDRIVERVERSIONS {
            dwSize: size_of::<DIDRIVERVERSIONS>() as u32,
            ..Default::default()
        };
        assert_eq!((d.GetVersions)(driver, &mut versions), S_OK);
        assert_eq!(versions.dwFirmwareRevision, 0x1322);
        assert_eq!(versions.dwFFDriverVersion, 0x0002_0000);

        // The legacy smoke test's lazy-open path.
        let mut wide: Vec<u16> = r"\\?\hid#vid_046d&pid_c29a#lazy-open-test"
            .encode_utf16()
            .chain(Some(0))
            .collect();
        let mut init = DIHIDFFINITINFO {
            dwSize: size_of::<DIHIDFFINITINFO>() as u32,
            pwszDeviceInterface: PWSTR(wide.as_mut_ptr()),
            GuidInstance: GUID::zeroed(),
        };
        assert_eq!(
            (d.DeviceID)(driver, 0x0800, 1, 1, 0, (&raw mut init).cast()),
            S_OK
        );

        // No broker: everything that needs it is DIERR_INPUTLOST, exactly as the
        // legacy provider reported when the pipe did not exist; invalid effects
        // are rejected before any connection attempt.
        assert_eq!((d.SetGain)(driver, 1, 5000), DIERR_INPUTLOST);
        let mut axis = 3u32;
        let mut direction = 1i32;
        let mut constant = DICONSTANTFORCE { lMagnitude: 500 };
        let mut effect = DIEFFECT {
            dwSize: size_of::<DIEFFECT>() as u32,
            dwFlags: DIEFF_OBJECTIDS | DIEFF_CARTESIAN,
            dwDuration: 250_000,
            dwGain: 10_000,
            cAxes: 1,
            rgdwAxes: &mut axis,
            rglDirection: &mut direction,
            cbTypeSpecificParams: size_of::<DICONSTANTFORCE>() as u32,
            lpvTypeSpecificParams: (&raw mut constant).cast(),
            ..Default::default()
        };
        let mut handle = 0;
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
        let mut periodic = DIPERIODIC {
            dwMagnitude: 500,
            lOffset: 0,
            dwPhase: 0,
            dwPeriod: 0,
        };
        effect.cbTypeSpecificParams = size_of::<DIPERIODIC>() as u32;
        effect.lpvTypeSpecificParams = (&raw mut periodic).cast();
        assert_eq!(
            (d.DownloadEffect)(
                driver,
                1,
                3,
                &mut handle,
                &mut effect,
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
        assert_eq!(
            (d.DeviceID)(driver, 0x0800, 1, 0, 0, (&raw mut init).cast()),
            S_OK
        );

        assert_eq!((d.base__.Release)(driver), 0);
        assert_eq!(can_unload_now(), S_OK);
        FreeLibrary(module).expect("FreeLibrary");
    }
}

#[test]
fn provider_dll_loads_exports_two_plain_names_and_unloads_100_times() {
    let path = locate_dll();
    eprintln!("loading {}", path.display());
    let path = HSTRING::from(path.as_os_str());
    for iteration in 0..100 {
        cycle(&path, iteration == 0);
    }
}
