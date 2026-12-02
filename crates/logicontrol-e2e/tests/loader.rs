// SPDX-License-Identifier: MIT
// Adapted from DFGT Control commit 426d7007a1d40e4d2de5c5873959620f9066ec1c
// (via native/tests/ComAbiSmoke.cpp).

//! Loader smoke test: loads the built `logicontrol_ffb.dll` for the current
//! target with `LoadLibraryW` ([`Dll::load`] checks that it exports exactly
//! `DllCanUnloadNow` and `DllGetClassObject` under their plain names and
//! resolves them with `GetProcAddress`), creates the effect driver through the
//! real exported entry point, runs a short lifecycle, releases everything,
//! checks `DllCanUnloadNow`, and unloads:
//!
//! - 100 times with no broker (every broker call is `DIERR_INPUTLOST`, fast);
//! - 50 times against a scripted broker on a unique `LOGICONTROL_IPC_INSTANCE`
//!   (download, start, stop and destroy a constant force), checking after
//!   every unload that no heartbeat thread of the DLL is left in the process.
//!
//! Everything runs in one test function because the DLL reads the instance
//! from the process environment. The file is its own test binary because it
//! counts the process's heartbeat threads, which no other test may disturb.
//! [`common::dll`] describes how the DLL is located.
//!
//! Never touches the registry, DirectInput, any device or the production pipe.

#[allow(dead_code)] // shared with the other binaries; this one uses part of it
mod common;

use common::*;
use logicontrol_ipc::testing::{Action, RecordedRequest, ScriptedServer, unique_instance};
use logicontrol_protocol::ipc::{Role, opcode};
use logicontrol_protocol::model::EffectPlaybackState;
use std::time::{Duration, Instant};
use windows::Win32::Devices::HumanInterfaceDevice::{
    DICONSTANTFORCE, DIEFF_CARTESIAN, DIEFF_OBJECTIDS, DIEFFECT, DIEP_ALLPARAMS, DIEP_NODOWNLOAD,
    DIPERIODIC, DISFFC_STOPALL,
};

/// The native-mode interface paths of the four supported wheels (Driving Force
/// GT, G27, G25, Driving Force Pro), as the legacy smoke tests named them.
const NATIVE_PATHS: [&str; 4] = [
    r"\\?\hid#vid_046d&pid_c29a#lazy-open-test",
    r"\\?\hid#vid_046d&pid_c29b#lazy-open-test",
    r"\\?\hid#vid_046d&pid_c299#lazy-open-test",
    r"\\?\hid#vid_046d&pid_c298#lazy-open-test",
];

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
fn no_broker_lifecycle(game: &Game<'_>) {
    assert_eq!(game.bind(NATIVE_PATHS[0]), S_OK);
    let mut storage = ConstantForce::new();
    let mut effect = storage.effect();
    let mut invalid = storage.invalid_periodic();
    let mut handle = 0;
    assert_eq!(game.set_gain(5000), DIERR_INPUTLOST);
    assert_eq!(
        game.download_raw(
            0,
            &mut handle,
            &mut effect,
            DIEP_ALLPARAMS | DIEP_NODOWNLOAD
        ),
        DIERR_INPUTLOST
    );
    assert_eq!(
        game.download_raw(0, &mut handle, &mut effect, DIEP_ALLPARAMS),
        DIERR_INPUTLOST
    );
    assert_eq!(handle, 0);
    assert_eq!(
        game.download_raw(
            3,
            &mut handle,
            &mut invalid,
            DIEP_ALLPARAMS | DIEP_NODOWNLOAD
        ),
        DIERR_INVALIDPARAM
    );
    assert_eq!(game.start(1), DIERR_INPUTLOST);
    assert_eq!(game.escape(), DIERR_UNSUPPORTED);
    assert_eq!(game.command(DISFFC_STOPALL), DIERR_INPUTLOST);
    assert_eq!(game.unbind(), S_OK);
}

/// The lifecycle against the scripted broker: bind, download, start, stop
/// and destroy a constant force, checking that the heartbeat thread runs
/// while connected.
fn broker_lifecycle(game: &Game<'_>, path: &str) {
    assert_eq!(game.bind(path), S_OK);
    let mut storage = ConstantForce::new();
    let mut effect = storage.effect();
    let mut handle = 0;
    assert_eq!(game.set_gain(7500), S_OK);
    assert_eq!(
        game.download_raw(0, &mut handle, &mut effect, DIEP_ALLPARAMS),
        S_OK
    );
    assert_ne!(handle, 0);
    assert_eq!(game.start(handle), S_OK);
    assert_eq!(game.status(handle), Ok(DIEGES_PLAYING));
    assert!(
        eventually(|| heartbeat_threads() == 1),
        "heartbeat thread not found while connected"
    );
    assert_eq!(game.stop(handle), S_OK);
    assert_eq!(game.destroy(handle), S_OK);
}

/// A broker that accepts everything: UpsertEffect allocates handles from 1
/// (one counter across connections, like the legacy engine) and effects
/// report `Playing`.
fn broker_handler() -> impl FnMut(&RecordedRequest) -> Action + Send + 'static {
    let mut next_handle = 1u32;
    move |request| match request.header.opcode {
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
        _ => Action::ok_empty(),
    }
}

/// Opcodes of the requests recorded on `connection`, in order.
fn opcodes(requests: &[RecordedRequest], connection: u32) -> Vec<u16> {
    requests
        .iter()
        .filter(|r| r.connection == connection)
        .map(|r| r.header.opcode)
        .collect()
}

/// A driver from a DLL with nothing of it alive yet.
fn fresh_game(dll: &Dll) -> Game<'_> {
    assert_eq!(dll.can_unload_now(), S_OK);
    dll.game()
}

#[test]
fn provider_dll_loads_connects_and_unloads_without_leaving_threads() {
    let _serial = serial();
    // Never the production pipe: a unique instance with no server yet.
    let instance = unique_instance();
    set_instance_env(&instance);
    assert_eq!(heartbeat_threads(), 0);

    // No broker: 100 cycles, each lifecycle well under a second.
    for iteration in 0..100 {
        let dll = Dll::load();
        if iteration == 0 {
            eprintln!("loading {}", dll.path.display());
        }
        let game = fresh_game(&dll);
        let started = Instant::now();
        no_broker_lifecycle(&game);
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_millis(250),
            "no-broker lifecycle took {elapsed:?}"
        );
        assert_eq!(game.release(), 0);
        dll.unload();
        assert_eq!(heartbeat_threads(), 0);
    }

    // A broker on the same instance: 50 connected cycles.
    let server = ScriptedServer::builder(Role::Provider)
        .instance(instance)
        .start(broker_handler())
        .expect("scripted broker");
    const CONNECTED_CYCLES: u32 = 50;
    for iteration in 0..CONNECTED_CYCLES {
        let dll = Dll::load();
        let game = fresh_game(&dll);
        let native = NATIVE_PATHS[iteration as usize % NATIVE_PATHS.len()];
        broker_lifecycle(&game, native);
        let released = Instant::now();
        assert_eq!(game.release(), 0);
        // The heartbeat was joined before DllCanUnloadNow could say S_OK
        // (`unload` checks both).
        dll.unload();
        // Release joins the heartbeat promptly (bounded by one request deadline).
        assert!(
            released.elapsed() < Duration::from_millis(600),
            "{:?}",
            released.elapsed()
        );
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
