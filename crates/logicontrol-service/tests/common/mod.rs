// SPDX-License-Identifier: GPL-3.0-or-later

//! The in-process broker comes from `logicontrol_service::testing`; this
//! module adds what only the service's own tests use: expected reports, a
//! provider DLL stand-in over the real provider pipe and raw control
//! connections.

#![allow(dead_code)]

pub use logicontrol_service::testing::*;

use logicontrol_client::{ControlApi, PipeControlClient};
use logicontrol_common::Micros;
use logicontrol_engine::{Coordinator, Mixer};
use logicontrol_hid::report::format_command;
use logicontrol_ipc::{ClientConnection, ConnectError, InstanceName, PipeName, Response};
use logicontrol_protocol::catalog::definition;
use logicontrol_protocol::ipc::StartFlags;
use logicontrol_protocol::ipc::hello::HelloRequest;
use logicontrol_protocol::ipc::provider::{EffectRequest, ProviderRequest, StartEffectRequest};
use logicontrol_protocol::ipc::{Arch, PROTOCOL_MINOR, ResultCode, Role};
use logicontrol_protocol::{
    ClassicWheelProtocol, EffectCommon, EffectDefinition, EffectParameters, EffectUpdateMask,
    FirmwareSlot, FirmwareSlotOperation, LogitechCommand, WheelModel,
};
use std::time::Duration;

/// The synthetic wheel's device path.
pub const DFGT_PATH: &str = "fake-hid";

/// Provider connections to a [`TestBroker`].
pub trait Providers {
    /// A provider DLL stand-in on the broker's instance.
    fn provider(&self) -> FakeProvider;
    /// As [`Providers::provider`], returning the connect error.
    fn try_provider(&self) -> Result<FakeProvider, ConnectError>;
}

impl Providers for TestBroker {
    fn provider(&self) -> FakeProvider {
        FakeProvider::connect(&self.instance).unwrap()
    }

    fn try_provider(&self) -> Result<FakeProvider, ConnectError> {
        FakeProvider::connect(&self.instance)
    }
}
// ------------------------------------------------------------- reports

pub fn dfgt() -> ClassicWheelProtocol {
    ClassicWheelProtocol::new(definition(WheelModel::DrivingForceGT))
}

pub fn framed(command: LogitechCommand) -> Vec<u8> {
    format_command(&command, 0, 8).unwrap()
}

pub fn stop_all() -> Vec<u8> {
    framed(dfgt().stop_all())
}

pub fn is_stop_all(report: &[u8]) -> bool {
    report == stop_all().as_slice()
}

/// The slot-0 report a constant effect of `magnitude` produces on a DFGT
/// with default settings, computed by the engine itself.
pub fn expected_constant_start(magnitude: i32) -> Vec<u8> {
    let mut coordinator = Coordinator::default();
    let now = Micros(0);
    coordinator.set_device_ready(true);
    let session = coordinator.open_session(now, None).unwrap();
    let handle = coordinator
        .upsert_effect(now, session, 0, EffectUpdateMask::ALL, &constant(magnitude))
        .unwrap();
    coordinator
        .start_effect(now, session, handle, 1, StartFlags::empty())
        .unwrap();
    let force = coordinator.render(now).software_force;
    assert_ne!(force, 0);
    framed(dfgt().constant(FirmwareSlot::CONSTANT, FirmwareSlotOperation::Start, force))
}

pub fn range_reports(degrees: i32) -> Vec<Vec<u8>> {
    dfgt()
        .range(degrees)
        .unwrap()
        .as_slice()
        .iter()
        .map(|c| framed(*c))
        .collect()
}

/// Whether `haystack` contains `needle` as a contiguous run.
pub fn contains_run(haystack: &[Vec<u8>], needle: &[Vec<u8>]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
}

pub fn constant(magnitude: i32) -> EffectDefinition {
    EffectDefinition {
        common: EffectCommon {
            duration_us: EffectCommon::INFINITE_DURATION,
            start_delay_us: 0,
            sample_period_us: 0,
            gain: 10_000,
            direction: 10_000,
            envelope: None,
            axis: 0,
        },
        parameters: EffectParameters::Constant { magnitude },
    }
}

// ------------------------------------------------------------- provider

pub fn provider_hello() -> HelloRequest {
    HelloRequest::new(Role::Provider, Arch::current(), PROTOCOL_MINOR, 0, [0; 20])
}

/// A provider DLL stand-in over the real provider pipe.
pub struct FakeProvider {
    pub connection: ClientConnection,
    pub session_id: u64,
}

impl FakeProvider {
    pub fn connect(instance: &InstanceName) -> Result<Self, ConnectError> {
        let name = PipeName::for_current_user(Role::Provider, Some(instance)).unwrap();
        let (connection, hello) = ClientConnection::connect_with_deadline(
            &name,
            &provider_hello(),
            Duration::from_secs(5),
            WAIT,
        )?;
        Ok(Self {
            connection,
            session_id: hello.session_id,
        })
    }

    pub fn send(&mut self, request: &ProviderRequest) -> Response {
        let (opcode, payload) = request.encode().unwrap();
        self.raw(opcode, &payload)
    }

    pub fn raw(&mut self, opcode: u16, payload: &[u8]) -> Response {
        self.connection.request(opcode, payload, WAIT).unwrap()
    }

    pub fn status(&mut self, request: &ProviderRequest) -> ResultCode {
        self.send(request).status
    }

    pub fn bind(&mut self, path: &str) -> ResultCode {
        self.status(&ProviderRequest::BindDevice { path: path.into() })
    }

    /// Creates a constant effect; returns its handle.
    pub fn upsert_constant(&mut self, magnitude: i32) -> Result<u32, ResultCode> {
        let response = self.send(&ProviderRequest::UpsertEffect(EffectRequest::new(
            0,
            EffectUpdateMask::ALL,
            constant(magnitude),
        )));
        if response.status == ResultCode::Ok {
            Ok(u32::from_le_bytes(
                response.payload[..4].try_into().unwrap(),
            ))
        } else {
            Err(response.status)
        }
    }

    pub fn start(&mut self, handle: u32) -> ResultCode {
        self.status(&ProviderRequest::StartEffect(StartEffectRequest {
            handle,
            iterations: 1,
            flags: 0,
        }))
    }

    pub fn stop(&mut self, handle: u32) -> ResultCode {
        self.status(&ProviderRequest::StopEffect { handle })
    }

    /// Bind, upload and start a constant force; returns the handle.
    pub fn play_constant(&mut self, magnitude: i32) -> u32 {
        assert_eq!(self.bind(DFGT_PATH), ResultCode::Ok);
        let handle = self.upsert_constant(magnitude).unwrap();
        assert_eq!(self.start(handle), ResultCode::Ok);
        handle
    }

    pub fn goodbye(self) {
        self.connection.close(WAIT);
    }
}

/// A raw control connection (for payloads the typed client cannot produce).
pub fn raw_control(instance: &InstanceName) -> ClientConnection {
    let name = PipeName::for_current_user(Role::Control, Some(instance)).unwrap();
    let hello = logicontrol_client::control_hello();
    ClientConnection::connect_with_deadline(&name, &hello, Duration::from_secs(5), WAIT)
        .unwrap()
        .0
}

pub fn overview(client: &mut PipeControlClient) -> logicontrol_protocol::control::Overview {
    client.overview(None).unwrap().unwrap()
}
