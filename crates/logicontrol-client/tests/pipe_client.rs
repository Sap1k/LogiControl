// SPDX-License-Identifier: GPL-3.0-or-later

//! `PipeControlClient` against the scripted IPC server on unique test instances.

use logicontrol_client::{ClientError, ControlApi, PipeControlClient, control_pipe_exists};
use logicontrol_common::{ConfigurationId, DeviceId, Severity};
use logicontrol_ipc::testing::{Action, RecordedRequest, ScriptedServer, unique_instance};
use logicontrol_protocol::LifecycleReason;
use logicontrol_protocol::control::*;
use logicontrol_protocol::ipc::hello::HelloRequest;
use logicontrol_protocol::ipc::{ErrorKind, ResultCode, Role, opcode};
use logicontrol_protocol::model::{
    DeviceLifecycleState, ForceTestDirection, RuntimeSettings, WheelIdentityStatus, WheelModel,
};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use time::OffsetDateTime;
use uuid::Uuid;

const WAIT: Duration = Duration::from_secs(5);

fn wheel_id() -> ConfigurationId {
    ConfigurationId(Uuid::from_u128(0x1234_5678_9abc_def0_1234_5678_9abc_def0))
}

fn timestamp() -> OffsetDateTime {
    OffsetDateTime::from_unix_timestamp(1_700_000_000).unwrap()
}

fn overview(revision: u64, emergency_stop_latched: bool) -> Overview {
    Overview {
        revision,
        device_ready: !emergency_stop_latched,
        emergency_stop_latched,
        has_active_effects: false,
        provider_session_count: 0,
        downloaded_effect_count: 0,
        pinned_device_id: None,
        active_configuration_id: Some(wheel_id()),
        lifecycle_state: DeviceLifecycleState::Attached,
        lifecycle_reason: LifecycleReason::OutputReady,
        active_executable_path: None,
        active_application_name: None,
        active_profile_name: None,
        active_settings: WheelTuningSettings::DEFAULT,
        wheels: vec![WheelControlInfo {
            configuration_id: wheel_id(),
            device_id: DeviceId::new(7),
            model: WheelModel::DrivingForceGT,
            display_name: "Driving Force GT".into(),
            vendor_id: 0x046D,
            presented_product_id: 0xC29A,
            version_number: 0x1350,
            device_path: r"\\?\hid#test".into(),
            lifecycle_state: DeviceLifecycleState::Attached,
            lifecycle_reason: LifecycleReason::OutputReady,
            is_selected: true,
            is_ready: true,
            minimum_range_degrees: 40,
            maximum_range_degrees: 900,
            discrete_ranges: Vec::new(),
            driver_service: None,
            driver_provider: None,
            driver_inf_path: None,
            input_report_len: 0,
            output_report_len: 0,
            feature_report_len: 0,
            identity_status: WheelIdentityStatus::Confirmed,
        }],
        telemetry: TelemetrySummary::default(),
        store_warning: None,
    }
}

fn profile() -> GameProfileInfo {
    GameProfileInfo {
        id: Uuid::from_u128(42),
        wheel_configuration_id: wheel_id(),
        name: "Game".into(),
        executable_path: r"C:\Games\game.exe".into(),
        product_name: "Game".into(),
        publisher: "Studio".into(),
        settings: WheelTuningSettings::DEFAULT,
        created_at: timestamp(),
        updated_at: timestamp(),
        last_used_at: None,
    }
}

fn profile_set() -> WheelProfileSet {
    WheelProfileSet {
        wheel_configuration_id: wheel_id(),
        model: WheelModel::DrivingForceGT,
        wheel_display_name: "Driving Force GT".into(),
        default_settings: WheelTuningSettings::DEFAULT,
        profiles: vec![profile()],
    }
}

fn upsert_request() -> UpsertProfileRequest {
    UpsertProfileRequest {
        wheel_configuration_id: wheel_id(),
        id: None,
        name: "Game".into(),
        executable_path: r"C:\Games\game.exe".into(),
        product_name: String::new(),
        publisher: String::new(),
        settings: WheelTuningSettings::DEFAULT,
    }
}

fn import_request() -> ImportRequest {
    ImportRequest {
        wheel_configuration_id: wheel_id(),
        document: ProfileExportDocument {
            schema_version: 1,
            model: WheelModel::DrivingForceGT,
            profiles: vec![],
        },
        conflict: ImportConflictPolicy::Skip,
        dry_run: true,
    }
}

fn force_test_request() -> ForceTestRequest {
    ForceTestRequest {
        wheel_configuration_id: wheel_id(),
        direction: ForceTestDirection::Left,
        model: WheelModel::DrivingForceGT,
        vendor_id: 0x046D,
        product_id: 0xC29A,
        revision: 0x1350,
    }
}

fn telemetry() -> BrokerTelemetryStatus {
    BrokerTelemetryStatus {
        ticks: 10,
        commands: 3,
        ..BrokerTelemetryStatus::default()
    }
}

fn input_snapshot() -> InputSnapshot {
    InputSnapshot {
        is_monitoring: true,
        sequence: 9,
        sampled_at: timestamp(),
        axes: vec![InputControlValue {
            usage_page: 1,
            usage: 0x30,
            name: "X".into(),
            raw_value: 512,
            logical_minimum: 0,
            logical_maximum: 1023,
            normalized_value: 0.5,
        }],
        pressed_buttons: vec![1, 3],
        error: None,
    }
}

fn diagnostic_entry() -> DiagnosticEntry {
    DiagnosticEntry {
        timestamp: timestamp(),
        severity: Severity::Warning,
        area: "test".into(),
        message: "hello".into(),
    }
}

fn broker_info() -> BrokerInfo {
    BrokerInfo {
        version: "0.3.0".into(),
        protocol_major: 2,
        protocol_minor: 0,
        pid: 1,
        executable_path: "broker.exe".into(),
        profile_store_path: "profiles.v2.json".into(),
        log_directory: "logs".into(),
        build_id: String::new(),
        fake_hid: true,
        soft_stop_enabled: false,
    }
}

fn runtime_settings() -> RuntimeSettings {
    RuntimeSettings {
        range_degrees: 540,
        idle_autocenter: 1_000,
        ..RuntimeSettings::DEFAULT
    }
}

fn to_vec<T: serde::Serialize>(value: &T) -> Vec<u8> {
    serde_json::to_vec(value).unwrap()
}

/// The reply a well-behaved broker sends for each opcode.
fn canned_reply(opcode_value: u16) -> Vec<u8> {
    match opcode_value {
        opcode::GET_OVERVIEW | opcode::SELECT_WHEEL => to_vec(&overview(5, false)),
        opcode::GET_PROFILES | opcode::SET_WHEEL_DEFAULT => to_vec(&profile_set()),
        opcode::VALIDATE_PROFILE => to_vec(&ValidationReport {
            issues: vec![ValidationIssue {
                field: "name".into(),
                kind: ErrorKind::NameRequired,
                message: "required".into(),
            }],
        }),
        opcode::UPSERT_PROFILE => to_vec(&profile()),
        opcode::IMPORT_PROFILES => to_vec(&ImportSummary {
            added: 0,
            replaced: 0,
            skipped: 0,
            rejected: 0,
            committed: false,
            entries: vec![],
        }),
        opcode::GET_RECENT_APPLICATIONS => to_vec(&vec![RecentApplicationInfo {
            executable_path: r"C:\Games\game.exe".into(),
            product_name: "Game".into(),
            publisher: "Studio".into(),
            last_seen_at: timestamp(),
        }]),
        opcode::GET_INPUT_SNAPSHOT => to_vec(&input_snapshot()),
        opcode::GET_DIAGNOSTICS => to_vec(&DiagnosticSnapshot {
            broker_version: "0.3.0".into(),
            operating_system: "Windows".into(),
            memory_integrity_enabled: Some(true),
            overview: overview(5, false),
            telemetry: telemetry(),
            recent_events: vec![diagnostic_entry()],
        }),
        opcode::GET_DIAGNOSTIC_EVENTS => to_vec(&DiagnosticEventPage {
            offset: 0,
            total_count: 1,
            entries: vec![diagnostic_entry()],
        }),
        opcode::GET_TELEMETRY => to_vec(&telemetry()),
        opcode::GET_RUNTIME_SETTINGS => to_vec(&runtime_settings()),
        opcode::SET_FORCE_TEST => to_vec(&ForceTestLease { lease_ms: 350 }),
        opcode::GET_BROKER_INFO => to_vec(&broker_info()),
        _ => Vec::new(),
    }
}

fn start_canned() -> ScriptedServer {
    ScriptedServer::start(Role::Control, |request| {
        Action::ok(canned_reply(request.header.opcode))
    })
    .unwrap()
}

fn client_for(server: &ScriptedServer) -> PipeControlClient {
    PipeControlClient::connect(Some(server.instance().as_str())).unwrap()
}

fn json_of(request: &RecordedRequest) -> Option<Value> {
    if request.payload.is_empty() {
        None
    } else {
        Some(serde_json::from_slice(&request.payload).unwrap())
    }
}

type Call = fn(&mut PipeControlClient);

/// One row per `ControlApi` method: the opcode and JSON expected on the wire,
/// and a call that checks the decoded result.
#[test]
fn every_method_sends_its_opcode_and_json_and_decodes_the_reply() {
    let wheel = json!(wheel_id().0.to_string());
    let cases: Vec<(&str, u16, Option<Value>, Call)> = vec![
        ("overview", opcode::GET_OVERVIEW, None, |c| {
            assert_eq!(c.overview(None).unwrap(), Some(overview(5, false)));
        }),
        (
            "overview since",
            opcode::GET_OVERVIEW,
            Some(json!({"ifChangedSince": 4})),
            |c| assert_eq!(c.overview(Some(4)).unwrap().unwrap().revision, 5),
        ),
        (
            "select_wheel",
            opcode::SELECT_WHEEL,
            Some(json!({"deviceId": 7})),
            |c| {
                assert_eq!(
                    c.select_wheel(DeviceId::new(7)).unwrap(),
                    overview(5, false)
                )
            },
        ),
        (
            "profiles",
            opcode::GET_PROFILES,
            Some(json!({"wheelConfigurationId": wheel})),
            |c| assert_eq!(c.profiles(wheel_id()).unwrap(), profile_set()),
        ),
        (
            "validate_profile",
            opcode::VALIDATE_PROFILE,
            Some(serde_json::to_value(upsert_request()).unwrap()),
            |c| {
                let report = c.validate_profile(&upsert_request()).unwrap();
                assert_eq!(report.issues[0].kind, ErrorKind::NameRequired);
            },
        ),
        (
            "upsert_profile",
            opcode::UPSERT_PROFILE,
            Some(serde_json::to_value(upsert_request()).unwrap()),
            |c| assert_eq!(c.upsert_profile(&upsert_request()).unwrap(), profile()),
        ),
        (
            "delete_profile",
            opcode::DELETE_PROFILE,
            Some(
                json!({"wheelConfigurationId": wheel, "profileId": Uuid::from_u128(42).to_string()}),
            ),
            |c| {
                c.delete_profile(&DeleteProfileRequest {
                    wheel_configuration_id: wheel_id(),
                    profile_id: Uuid::from_u128(42),
                })
                .unwrap()
            },
        ),
        (
            "set_wheel_default",
            opcode::SET_WHEEL_DEFAULT,
            Some(
                serde_json::to_value(SetWheelDefaultRequest {
                    wheel_configuration_id: wheel_id(),
                    settings: WheelTuningSettings::DEFAULT,
                })
                .unwrap(),
            ),
            |c| {
                let set = c
                    .set_wheel_default(&SetWheelDefaultRequest {
                        wheel_configuration_id: wheel_id(),
                        settings: WheelTuningSettings::DEFAULT,
                    })
                    .unwrap();
                assert_eq!(set, profile_set());
            },
        ),
        (
            "import_profiles",
            opcode::IMPORT_PROFILES,
            Some(serde_json::to_value(import_request()).unwrap()),
            |c| assert!(!c.import_profiles(&import_request()).unwrap().committed),
        ),
        (
            "remove_wheel_configuration",
            opcode::REMOVE_WHEEL_CONFIGURATION,
            Some(json!({"wheelConfigurationId": wheel})),
            |c| c.remove_wheel_configuration(wheel_id()).unwrap(),
        ),
        (
            "recent_applications",
            opcode::GET_RECENT_APPLICATIONS,
            None,
            |c| {
                let apps = c.recent_applications().unwrap();
                assert_eq!(apps.len(), 1);
                assert_eq!(apps[0].last_seen_at, timestamp());
            },
        ),
        (
            "start_input_monitor",
            opcode::START_INPUT_MONITOR,
            None,
            |c| c.start_input_monitor().unwrap(),
        ),
        (
            "input_snapshot",
            opcode::GET_INPUT_SNAPSHOT,
            Some(json!({"afterSequence": 8})),
            |c| assert_eq!(c.input_snapshot(8).unwrap(), Some(input_snapshot())),
        ),
        (
            "stop_input_monitor",
            opcode::STOP_INPUT_MONITOR,
            None,
            |c| c.stop_input_monitor().unwrap(),
        ),
        ("diagnostics", opcode::GET_DIAGNOSTICS, None, |c| {
            let snapshot = c.diagnostics().unwrap();
            assert_eq!(snapshot.memory_integrity_enabled, Some(true));
            assert_eq!(snapshot.recent_events, vec![diagnostic_entry()]);
        }),
        (
            "diagnostic_events",
            opcode::GET_DIAGNOSTIC_EVENTS,
            Some(json!({"offset": 0, "count": 50, "minSeverity": "warning"})),
            |c| {
                let page = c
                    .diagnostic_events(&DiagnosticPageRequest {
                        offset: 0,
                        count: 50,
                        min_severity: Some(Severity::Warning),
                    })
                    .unwrap();
                assert_eq!(page.total_count, 1);
            },
        ),
        ("telemetry", opcode::GET_TELEMETRY, None, |c| {
            assert_eq!(c.telemetry().unwrap(), telemetry())
        }),
        (
            "runtime_settings",
            opcode::GET_RUNTIME_SETTINGS,
            None,
            |c| assert_eq!(c.runtime_settings().unwrap(), runtime_settings()),
        ),
        (
            "set_runtime_settings",
            opcode::SET_RUNTIME_SETTINGS,
            Some(serde_json::to_value(runtime_settings()).unwrap()),
            |c| c.set_runtime_settings(&runtime_settings()).unwrap(),
        ),
        ("emergency_stop", opcode::EMERGENCY_STOP, None, |c| {
            c.emergency_stop().unwrap()
        }),
        (
            "reset_emergency_stop",
            opcode::RESET_EMERGENCY_STOP,
            Some(json!({"confirm": true})),
            |c| c.reset_emergency_stop().unwrap(),
        ),
        (
            "set_force_test",
            opcode::SET_FORCE_TEST,
            Some(serde_json::to_value(force_test_request()).unwrap()),
            |c| {
                let lease = c.set_force_test(&force_test_request()).unwrap();
                assert_eq!(lease.lease_ms, 350);
            },
        ),
        ("broker_info", opcode::GET_BROKER_INFO, None, |c| {
            assert_eq!(c.broker_info().unwrap(), broker_info())
        }),
        (
            "shutdown",
            opcode::SHUTDOWN,
            Some(json!({"reason": "test"})),
            |c| c.shutdown("test").unwrap(),
        ),
    ];

    let server = start_canned();
    let mut client = client_for(&server);
    for (index, (name, expected_opcode, expected_json, call)) in cases.iter().enumerate() {
        call(&mut client);
        // Hello is request 0.
        let requests = server.wait_for_requests(index + 2, WAIT);
        let request = &requests[index + 1];
        assert_eq!(request.header.opcode, *expected_opcode, "{name}");
        assert_eq!(&json_of(request), expected_json, "{name}");
    }
    assert!(client.is_connected());
}

#[test]
fn hello_identifies_a_control_client() {
    let server = start_canned();
    let client = client_for(&server);
    let hello = client.hello().copied().unwrap();
    assert_eq!(hello.session_id, 1);
    let first = &server.wait_for_requests(1, WAIT)[0];
    assert_eq!(first.header.opcode, opcode::HELLO);
    let request = HelloRequest::decode(&first.payload).unwrap();
    assert_eq!(request.role(), Some(Role::Control));
    assert_eq!(request, logicontrol_client::control_hello());
}

#[test]
fn empty_replies_mean_not_modified() {
    let server = ScriptedServer::start(Role::Control, |_| Action::ok_empty()).unwrap();
    let mut client = client_for(&server);
    assert_eq!(client.overview(Some(5)).unwrap(), None);
    assert_eq!(client.input_snapshot(9).unwrap(), None);
    // An empty body where a record is required is a protocol error, not a panic.
    assert!(matches!(
        client.broker_info(),
        Err(ClientError::Protocol(_))
    ));
    assert!(client.is_connected());
}

/// Port of the legacy `BrokerControlClientTests` round trip (status,
/// settings, telemetry, Emergency Stop latch and reset) against a scripted
/// broker that keeps the same state.
#[test]
fn round_trips_status_settings_telemetry_and_emergency_stop() {
    #[derive(Default)]
    struct State {
        settings: Option<RuntimeSettings>,
        latched: bool,
        commands: u64,
    }
    let state = Arc::new(Mutex::new(State::default()));
    let server = {
        let state = Arc::clone(&state);
        ScriptedServer::start(Role::Control, move |request| {
            let mut state = state.lock().unwrap();
            state.commands += 1;
            match request.header.opcode {
                opcode::GET_OVERVIEW => {
                    Action::ok(to_vec(&overview(state.commands, state.latched)))
                }
                opcode::GET_RUNTIME_SETTINGS => {
                    Action::ok(to_vec(&state.settings.unwrap_or(RuntimeSettings::DEFAULT)))
                }
                opcode::SET_RUNTIME_SETTINGS => {
                    let settings: RuntimeSettings =
                        serde_json::from_slice(&request.payload).unwrap();
                    state.settings = Some(settings);
                    Action::ok_empty()
                }
                opcode::GET_TELEMETRY => Action::ok(to_vec(&BrokerTelemetryStatus {
                    commands: state.commands,
                    ..BrokerTelemetryStatus::default()
                })),
                opcode::EMERGENCY_STOP => {
                    state.latched = true;
                    Action::ok_empty()
                }
                opcode::RESET_EMERGENCY_STOP => {
                    let reset: ResetEmergencyStopRequest =
                        serde_json::from_slice(&request.payload).unwrap();
                    if reset.confirm {
                        state.latched = false;
                        Action::ok_empty()
                    } else {
                        Action::error(
                            ResultCode::InvalidArgument,
                            ErrorKind::ConfirmationRequired,
                            "confirm",
                            "confirmation required",
                        )
                    }
                }
                _ => Action::Close,
            }
        })
        .unwrap()
    };
    let mut client = client_for(&server);
    let status = client.overview(None).unwrap().unwrap();
    assert!(status.device_ready);
    assert!(!status.has_active_effects);
    assert_eq!(status.provider_session_count, 0);

    let settings = client.runtime_settings().unwrap();
    let updated = RuntimeSettings {
        range_degrees: 540,
        idle_autocenter: 1_000,
        ..settings
    };
    client.set_runtime_settings(&updated).unwrap();
    assert_eq!(client.runtime_settings().unwrap(), updated);

    assert!(client.telemetry().unwrap().commands > 0);
    client.emergency_stop().unwrap();
    let status = client.overview(None).unwrap().unwrap();
    assert!(status.emergency_stop_latched);
    assert!(!status.device_ready);
    client.reset_emergency_stop().unwrap();
    let status = client.overview(None).unwrap().unwrap();
    assert!(!status.emergency_stop_latched);
    assert!(status.device_ready);
}

#[test]
fn broker_errors_decode_with_and_without_field() {
    let server = ScriptedServer::with_script(
        Role::Control,
        vec![
            Action::error(
                ResultCode::Conflict,
                ErrorKind::DuplicateExecutable,
                "executablePath",
                "already has a profile",
            ),
            Action::error(ResultCode::Conflict, ErrorKind::ProviderActive, "", "busy"),
            // Unknown kinds decode as Unspecified.
            Action::Reply {
                status: ResultCode::StorageError,
                payload: {
                    let mut body = logicontrol_protocol::ipc::error_body::ErrorBody::new(
                        ErrorKind::Unspecified,
                        "",
                        "",
                    )
                    .encode();
                    body[0] = 0xEE;
                    body[1] = 0xEE;
                    body
                },
            },
        ],
    )
    .unwrap();
    let mut client = client_for(&server);
    assert_eq!(
        client.upsert_profile(&upsert_request()).unwrap_err(),
        ClientError::Broker {
            code: ResultCode::Conflict,
            kind: ErrorKind::DuplicateExecutable,
            field: Some("executablePath".into()),
            message: "already has a profile".into(),
        }
    );
    assert_eq!(
        client.set_force_test(&force_test_request()).unwrap_err(),
        ClientError::Broker {
            code: ResultCode::Conflict,
            kind: ErrorKind::ProviderActive,
            field: None,
            message: "busy".into(),
        }
    );
    let error = client.delete_profile(&DeleteProfileRequest {
        wheel_configuration_id: wheel_id(),
        profile_id: Uuid::nil(),
    });
    assert_eq!(
        error.unwrap_err(),
        ClientError::Broker {
            code: ResultCode::StorageError,
            kind: ErrorKind::Unspecified,
            field: None,
            message: String::new(),
        }
    );
    // Error replies keep the connection.
    assert!(client.is_connected());
}

#[test]
fn bad_replies_are_protocol_errors() {
    let server = ScriptedServer::with_script(
        Role::Control,
        vec![
            Action::ok(b"{not json".to_vec()),
            Action::ok(b"{\"version\": 3}".to_vec()),
            Action::Reply {
                status: ResultCode::InvalidArgument,
                payload: vec![1, 2, 3],
            },
            Action::Raw({
                // Unknown result code: a transport-level protocol fault.
                let mut bytes = logicontrol_protocol::ipc::frame::FrameHeader::response(
                    opcode::GET_TELEMETRY,
                    5,
                    ResultCode::InvalidArgument,
                    0,
                )
                .encode();
                bytes[24..28].copy_from_slice(&99i32.to_le_bytes());
                bytes.to_vec()
            }),
        ],
    )
    .unwrap();
    let mut client = client_for(&server);
    assert!(matches!(
        client.broker_info(),
        Err(ClientError::Protocol(_))
    ));
    assert!(matches!(
        client.broker_info(),
        Err(ClientError::Protocol(_))
    ));
    assert!(matches!(client.telemetry(), Err(ClientError::Protocol(_))));
    assert!(client.is_connected(), "a valid frame keeps the connection");
    assert!(matches!(client.telemetry(), Err(ClientError::Protocol(_))));
    assert!(
        !client.is_connected(),
        "a broken frame drops the connection"
    );
}

#[test]
fn not_running_when_no_pipe_exists() {
    let instance = unique_instance();
    assert_eq!(control_pipe_exists(Some(instance.as_str())), Ok(false));
    assert_eq!(
        PipeControlClient::connect(Some(instance.as_str())).unwrap_err(),
        ClientError::NotRunning
    );
    let mut client = PipeControlClient::disconnected(Some(instance.as_str())).unwrap();
    assert!(!client.is_connected());
    assert_eq!(
        client.emergency_stop().unwrap_err(),
        ClientError::NotRunning
    );
}

#[test]
fn version_mismatch_and_hello_refusals() {
    let server = ScriptedServer::builder(Role::Control)
        .manual_hello()
        .start(|request| {
            let body = logicontrol_protocol::ipc::error_body::ErrorBody::new(
                ErrorKind::Unspecified,
                "",
                "old",
            )
            .encode();
            let header = logicontrol_protocol::ipc::frame::FrameHeader {
                major: 3,
                minor: 2,
                ..logicontrol_protocol::ipc::frame::FrameHeader::response(
                    request.header.opcode,
                    request.header.request_id,
                    ResultCode::VersionMismatch,
                    body.len() as u32,
                )
            };
            let mut bytes = header.encode().to_vec();
            bytes.extend_from_slice(&body);
            Action::Raw(bytes)
        })
        .unwrap();
    assert_eq!(
        PipeControlClient::connect(Some(server.instance().as_str())).unwrap_err(),
        ClientError::VersionMismatch {
            broker_major: 3,
            broker_minor: 2
        }
    );

    let full = ScriptedServer::builder(Role::Control)
        .manual_hello()
        .start(|_| {
            Action::error(
                ResultCode::DeviceFull,
                ErrorKind::Unspecified,
                "",
                "8 connections",
            )
        })
        .unwrap();
    assert_eq!(
        PipeControlClient::connect(Some(full.instance().as_str())).unwrap_err(),
        ClientError::Broker {
            code: ResultCode::DeviceFull,
            kind: ErrorKind::Unspecified,
            field: None,
            message: "8 connections".into(),
        }
    );
}

#[test]
fn timeout_disconnects_and_the_next_call_reconnects_once() {
    let server = ScriptedServer::with_script(
        Role::Control,
        vec![Action::NoReply, Action::ok(to_vec(&broker_info()))],
    )
    .unwrap();
    let mut client = client_for(&server);
    client.set_request_deadline(Duration::from_millis(150));
    assert_eq!(client.request_deadline(), Duration::from_millis(150));
    let started = Instant::now();
    assert_eq!(client.emergency_stop().unwrap_err(), ClientError::Timeout);
    assert!(started.elapsed() < WAIT);
    assert!(!client.is_connected());
    // The failed call did not reconnect; the next one does (exactly once).
    assert_eq!(server.connections(), 1);
    client.set_request_deadline(WAIT);
    assert_eq!(client.broker_info().unwrap(), broker_info());
    assert!(client.is_connected());
    assert_eq!(server.connections(), 2);
}

#[test]
fn disconnect_is_reported_and_reconnect_recovers() {
    let server = ScriptedServer::with_script(
        Role::Control,
        vec![Action::CloseMidReply, Action::ok(to_vec(&telemetry()))],
    )
    .unwrap();
    let mut client = client_for(&server);
    assert_eq!(client.telemetry().unwrap_err(), ClientError::Disconnected);
    assert!(!client.is_connected());
    client.reconnect().unwrap();
    assert!(client.is_connected());
    assert_eq!(client.telemetry().unwrap(), telemetry());
}

#[test]
fn reconnect_after_the_broker_went_away_is_not_running() {
    let server = start_canned();
    let instance = server.instance().as_str().to_owned();
    let mut client = client_for(&server);
    assert!(control_pipe_exists(Some(&instance)).unwrap());
    server.stop();
    assert!(!control_pipe_exists(Some(&instance)).unwrap());
    assert_eq!(client.telemetry().unwrap_err(), ClientError::Disconnected);
    assert_eq!(client.telemetry().unwrap_err(), ClientError::NotRunning);
    assert_eq!(client.reconnect().unwrap_err(), ClientError::NotRunning);
}

#[test]
fn drop_sends_goodbye() {
    let server = start_canned();
    let client = client_for(&server);
    drop(client);
    let requests = server.wait_for_requests(2, WAIT);
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].header.opcode, opcode::GOODBYE);
    assert!(requests[1].payload.is_empty());
}

#[test]
fn drop_after_a_failure_sends_nothing() {
    let server = ScriptedServer::with_script(Role::Control, vec![Action::Close]).unwrap();
    let mut client = client_for(&server);
    assert_eq!(client.telemetry().unwrap_err(), ClientError::Disconnected);
    drop(client);
    std::thread::sleep(Duration::from_millis(50));
    let opcodes: Vec<u16> = server.requests().iter().map(|r| r.header.opcode).collect();
    assert_eq!(opcodes, [opcode::HELLO, opcode::GET_TELEMETRY]);
}

#[test]
fn no_instance_selects_the_production_name() {
    // The production name is only computed, never connected to, when the
    // variable is unset; with it set this test exercises the test instance.
    let client = PipeControlClient::disconnected(None).unwrap();
    assert!(!client.pipe_name().as_str().contains(".t"));
    assert!(client.pipe_name().as_str().ends_with(".control"));
}
