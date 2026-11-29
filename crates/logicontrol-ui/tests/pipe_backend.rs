// SPDX-License-Identifier: GPL-3.0-or-later

//! The real `ApiFactory` path end to end over real named pipes, against
//! `logicontrol_ipc::testing::ScriptedServer` on a unique instance (never
//! the production pipe names, no broker, no hardware).

use std::sync::mpsc;
use std::time::{Duration, Instant};

use logicontrol_client::{ClientError, ControlApi, SHORT_REQUEST_DEADLINE};
use logicontrol_ipc::testing::{Action, ScriptedServer, unique_instance};
use logicontrol_protocol::ipc::{ResultCode, Role, opcode};
use logicontrol_ui::connection;
use logicontrol_ui::fake::FakeBroker;
use logicontrol_ui::reduce::{Request, Response, SafetyRequest, UiEvent, reduce};
use logicontrol_ui::state::{AppState, Connection, Purpose};
use logicontrol_ui::worker::{RequestWorker, SafetyWorker, Sink};

const WAIT: Duration = Duration::from_secs(20);

fn overview_json() -> Vec<u8> {
    let overview = FakeBroker::demo()
        .connect()
        .overview(None)
        .unwrap()
        .unwrap();
    serde_json::to_vec(&overview).unwrap()
}

fn answer_overview(request: &logicontrol_ipc::testing::RecordedRequest) -> Action {
    match request.header.opcode {
        opcode::GET_OVERVIEW => Action::ok(overview_json()),
        _ => Action::ok_empty(),
    }
}

fn channel_sink() -> (Sink, mpsc::Receiver<UiEvent>) {
    let (tx, rx) = mpsc::channel();
    let tx = std::sync::Mutex::new(tx);
    let sink: Sink = std::sync::Arc::new(move |event| {
        let _ = tx.lock().unwrap().send(event);
    });
    (sink, rx)
}

fn completed(rx: &mpsc::Receiver<UiEvent>) -> Result<Response, ClientError> {
    match rx.recv_timeout(WAIT).expect("a completion") {
        UiEvent::Completed { result, .. } => result,
        other => panic!("unexpected {other:?}"),
    }
}

#[test]
fn request_worker_connects_lazily_and_reconnects_once_per_request() {
    let instance = unique_instance();
    let server = ScriptedServer::builder(Role::Control)
        .instance(instance.clone())
        .start(answer_overview)
        .unwrap();
    let (main, _safety) = connection::pipe_factories(Some(instance.as_str().to_owned()));
    let (sink, rx) = channel_sink();
    let worker = RequestWorker::spawn(main, sink).unwrap();
    assert_eq!(server.connections(), 0, "lazy: nothing connected yet");

    worker.submit(
        1,
        Request::Overview {
            if_changed_since: None,
        },
    );
    match completed(&rx) {
        Ok(Response::Overview(Some(o))) => assert!(!o.wheels.is_empty()),
        other => panic!("{other:?}"),
    }
    assert_eq!(server.connections(), 1);

    // The broker goes away: the next request fails with the transport error.
    server.stop();
    worker.submit(
        2,
        Request::Overview {
            if_changed_since: None,
        },
    );
    let error = completed(&rx).unwrap_err();
    assert!(
        matches!(error, ClientError::NotRunning | ClientError::Disconnected),
        "{error:?}"
    );
    // While it is gone each request makes one attempt and reports NotRunning.
    worker.submit(
        3,
        Request::Overview {
            if_changed_since: None,
        },
    );
    assert_eq!(completed(&rx).unwrap_err(), ClientError::NotRunning);

    // A broker appears again: the next request reconnects by itself.
    let again = ScriptedServer::builder(Role::Control)
        .instance(instance)
        .start(answer_overview)
        .unwrap();
    worker.submit(
        4,
        Request::Overview {
            if_changed_since: None,
        },
    );
    assert!(matches!(completed(&rx), Ok(Response::Overview(Some(_)))));
    assert_eq!(again.connections(), 1);
}

#[test]
fn version_mismatch_reaches_the_state_model_as_its_own_state() {
    let server = ScriptedServer::builder(Role::Control)
        .manual_hello()
        .start(|request| {
            let body = logicontrol_protocol::ipc::error_body::ErrorBody::new(
                logicontrol_protocol::ipc::ErrorKind::Unspecified,
                "",
                "old",
            )
            .encode();
            let header = logicontrol_protocol::ipc::frame::FrameHeader {
                major: 3,
                minor: 1,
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
    let mut api = connection::main_client(Some(server.instance().as_str()));
    let result = api.overview(None).map(Response::Overview);
    assert!(matches!(
        result,
        Err(ClientError::VersionMismatch {
            broker_major: 3,
            broker_minor: 1
        })
    ));

    let mut state = AppState::default();
    let id = state.begin(Purpose::Refresh);
    state.refresh_in_flight = Some(id);
    reduce(&mut state, UiEvent::Completed { id, result });
    assert_eq!(
        state.connection,
        Connection::VersionMismatch { major: 3, minor: 1 }
    );
}

#[test]
fn safety_client_uses_the_short_deadline() {
    let server = ScriptedServer::start(Role::Control, |request| match request.header.opcode {
        // Far slower than the safety deadline, far faster than the default.
        opcode::EMERGENCY_STOP => Action::ok_empty().delayed(Duration::from_millis(1_500)),
        _ => Action::ok_empty(),
    })
    .unwrap();
    let (_main, safety) = connection::pipe_factories(Some(server.instance().as_str().to_owned()));
    let (sink, rx) = channel_sink();
    let worker = SafetyWorker::spawn(safety, sink).unwrap();
    let started = Instant::now();
    worker.submit(1, SafetyRequest::EmergencyStop);
    assert_eq!(completed(&rx).unwrap_err(), ClientError::Timeout);
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_millis(1_400),
        "timed out after {elapsed:?}, deadline {SHORT_REQUEST_DEADLINE:?}"
    );
}

#[test]
fn not_running_is_reported_without_a_server() {
    let mut api = connection::main_client(Some(unique_instance().as_str()));
    assert_eq!(api.overview(None).unwrap_err(), ClientError::NotRunning);
}
