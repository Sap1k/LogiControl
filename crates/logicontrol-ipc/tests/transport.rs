// SPDX-License-Identifier: GPL-3.0-or-later

//! Transport tests over real named pipes on unique test instances.

#![cfg(feature = "testing")]

use logicontrol_common::CancelToken;
use logicontrol_ipc::testing::{Action, RawClient, RawReadError, ScriptedServer, unique_instance};
use logicontrol_ipc::{
    AcceptError, BindError, ClientConnection, ConnectError, ConnectionCanceller, Frame,
    HelloAccept, HelloRefusal, Listener, PipeName, ProtocolFault, RequestError, ServerSession,
    SessionConfig, SessionEnd, UserSid, Violation, pipe_exists,
};
use logicontrol_protocol::ipc::error_body::ErrorBody;
use logicontrol_protocol::ipc::frame::{FrameHeader, HeaderError, OpcodeError};
use logicontrol_protocol::ipc::hello::{HelloRequest, HelloResponse};
use logicontrol_protocol::ipc::limits::CONTROL_MAX_PAYLOAD;
use logicontrol_protocol::ipc::{Arch, ErrorKind, FrameFlags, ResultCode, Role, opcode};
use std::num::NonZeroU64;
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(2);
const LONG: Duration = Duration::from_secs(10);

fn hello(role: Role) -> HelloRequest {
    HelloRequest::new(role, Arch::current(), 0, 0x0003_0000, [0; 20])
}

fn name(role: Role) -> PipeName {
    PipeName::for_current_user(role, Some(&unique_instance())).unwrap()
}

/// A real-session server: every connection goes through `ServerSession`;
/// requests are echoed (payload back with `Ok`), Goodbye ends the session.
struct SessionServer {
    name: PipeName,
    cancel: CancelToken,
    acceptor: Option<JoinHandle<()>>,
    workers: Arc<Mutex<Vec<JoinHandle<()>>>>,
    cancellers: Arc<Mutex<Vec<ConnectionCanceller>>>,
    ends: Receiver<SessionEnd>,
    frames: Receiver<Frame>,
}

impl SessionServer {
    fn start(role: Role, config: SessionConfig) -> Self {
        Self::start_with(role, config, |_| None)
    }

    /// `refuse` may refuse a Hello.
    fn start_with(
        role: Role,
        config: SessionConfig,
        refuse: fn(&HelloRequest) -> Option<HelloRefusal>,
    ) -> Self {
        let name = name(role);
        let mut listener = Listener::bind_first(&name).unwrap();
        let cancel = CancelToken::new();
        let workers = Arc::new(Mutex::new(Vec::new()));
        let cancellers = Arc::new(Mutex::new(Vec::new()));
        let (end_tx, ends) = channel();
        let (frame_tx, frames) = channel();
        let acceptor = {
            let cancel = cancel.clone();
            let workers = Arc::clone(&workers);
            let cancellers = Arc::clone(&cancellers);
            std::thread::spawn(move || {
                let mut next_session = 1u64;
                while let Ok(connection) = listener.accept(&cancel) {
                    cancellers.lock().unwrap().push(connection.canceller());
                    let end_tx = end_tx.clone();
                    let frame_tx = frame_tx.clone();
                    let session_id = NonZeroU64::new(next_session).unwrap();
                    next_session += 1;
                    let worker = std::thread::spawn(move || {
                        let mut session = ServerSession::new(connection, config);
                        let end = run_session(&mut session, session_id, refuse, &frame_tx);
                        let _ = end_tx.send(end);
                    });
                    workers.lock().unwrap().push(worker);
                }
            })
        };
        Self {
            name,
            cancel,
            acceptor: Some(acceptor),
            workers,
            cancellers,
            ends,
            frames,
        }
    }

    fn next_end(&self) -> SessionEnd {
        self.ends.recv_timeout(LONG).expect("session ended")
    }
}

fn run_session(
    session: &mut ServerSession,
    session_id: NonZeroU64,
    refuse: fn(&HelloRequest) -> Option<HelloRefusal>,
    frames: &std::sync::mpsc::Sender<Frame>,
) -> SessionEnd {
    let admitted = session.handshake(|hello| match refuse(hello) {
        Some(refusal) => Err(refusal),
        None => Ok(HelloAccept {
            session_id,
            broker_version: 0x0003_0000,
            capabilities: 0,
        }),
    });
    if let Err(end) = admitted {
        return end;
    }
    loop {
        let request = match session.next_request() {
            Ok(request) => request,
            Err(end) => return end,
        };
        let _ = frames.send(request.clone());
        if request.payload == b"malformed" {
            let body = ErrorBody::new(ErrorKind::MalformedRequest, "", "bad JSON");
            if let Err(end) =
                session.reply_malformed(&request.header, ResultCode::InvalidArgument, &body)
            {
                return end;
            }
            continue;
        }
        if let Err(end) = session.reply(&request.header, &request.payload) {
            return end;
        }
        if request.header.opcode == opcode::GOODBYE {
            return SessionEnd::Disconnected;
        }
    }
}

impl Drop for SessionServer {
    fn drop(&mut self) {
        self.cancel.cancel();
        if let Some(acceptor) = self.acceptor.take() {
            let _ = acceptor.join();
        }
        for canceller in self.cancellers.lock().unwrap().iter() {
            canceller.cancel();
        }
        for worker in std::mem::take(&mut *self.workers.lock().unwrap()) {
            let _ = worker.join();
        }
    }
}

/// Opens a raw connection and performs a valid Hello with request ID 1.
fn raw_after_hello(name: &PipeName) -> RawClient {
    let mut raw = RawClient::connect(name, WAIT).unwrap();
    let payload = hello(name.role()).encode();
    raw.send(
        &FrameHeader::request(opcode::HELLO, payload.len() as u32, 1),
        &payload,
        WAIT,
    )
    .unwrap();
    let (header, payload) = raw.read_frame(WAIT).unwrap();
    assert_eq!(header.status, 0);
    HelloResponse::decode(&payload).unwrap();
    raw
}

fn read_error(raw: &mut RawClient) -> (FrameHeader, ErrorBody) {
    let (header, payload) = raw.read_frame(WAIT).unwrap();
    assert_eq!(
        header.flags,
        (FrameFlags::RESPONSE | FrameFlags::ERROR).bits()
    );
    (header, ErrorBody::decode(&payload).unwrap())
}

#[test]
fn frames_round_trip_and_request_ids_increase() {
    let server = SessionServer::start(Role::Control, SessionConfig::default());
    let (mut client, response) =
        ClientConnection::connect(&server.name, &hello(Role::Control), WAIT).unwrap();
    assert_eq!(response.session_id, 1);
    assert_eq!(response.max_payload, CONTROL_MAX_PAYLOAD);
    assert_eq!(response.heartbeat_ms, 100);
    assert_eq!(response.lease_ms, 350);
    assert_eq!(client.max_payload(), CONTROL_MAX_PAYLOAD);
    for (index, payload) in [b"{}".to_vec(), Vec::new(), vec![7u8; 100_000]]
        .into_iter()
        .enumerate()
    {
        let reply = client
            .request(opcode::GET_BROKER_INFO, &payload, WAIT)
            .unwrap();
        assert_eq!(reply.status, ResultCode::Ok);
        assert_eq!(reply.payload, payload);
        let seen = server.frames.recv_timeout(WAIT).unwrap();
        assert_eq!(seen.header.request_id, index as u64 + 2);
        assert_eq!(seen.header.opcode, opcode::GET_BROKER_INFO);
        assert_eq!(seen.payload, payload);
    }
    client.close(WAIT);
    assert!(matches!(server.next_end(), SessionEnd::Disconnected));
}

#[test]
fn oversize_payload_is_refused_without_being_read() {
    let server = SessionServer::start(Role::Control, SessionConfig::default());
    let mut raw = raw_after_hello(&server.name);
    // Only the header is sent: the server must answer without waiting for 4 MiB.
    let header = FrameHeader::request(opcode::GET_OVERVIEW, CONTROL_MAX_PAYLOAD + 1, 2);
    raw.send(&header, &[], WAIT).unwrap();
    let (reply, body) = read_error(&mut raw);
    assert_eq!(reply.status, i32::from(ResultCode::ProtocolError));
    assert_eq!(reply.request_id, 2);
    assert_eq!(body.kind, ErrorKind::MalformedRequest);
    assert!(raw.expect_eof(WAIT));
    assert!(matches!(
        server.next_end(),
        SessionEnd::Closed(Violation::Header(HeaderError::PayloadTooLarge { .. }))
    ));
}

#[test]
fn bad_magic_closes_without_reply() {
    let server = SessionServer::start(Role::Provider, SessionConfig::default());
    let mut raw = raw_after_hello(&server.name);
    let mut bytes = FrameHeader::request(opcode::HEARTBEAT, 0, 2).encode();
    bytes[0..4].copy_from_slice(b"LCv1");
    raw.write(&bytes, WAIT).unwrap();
    assert!(raw.expect_eof(WAIT));
    assert!(matches!(
        server.next_end(),
        SessionEnd::Closed(Violation::Header(HeaderError::BadMagic))
    ));
}

#[test]
fn major_mismatch_gets_version_mismatch_then_close() {
    let server = SessionServer::start(Role::Control, SessionConfig::default());
    let mut raw = RawClient::connect(&server.name, WAIT).unwrap();
    let header = FrameHeader {
        major: 3,
        ..FrameHeader::request(opcode::HELLO, 0, 1)
    };
    raw.send(&header, &[], WAIT).unwrap();
    let (reply, _body) = read_error(&mut raw);
    assert_eq!(reply.status, i32::from(ResultCode::VersionMismatch));
    assert_eq!(reply.major, 2, "written with the broker's own major");
    assert_eq!(reply.opcode, opcode::HELLO);
    assert!(raw.expect_eof(WAIT));
    assert!(matches!(
        server.next_end(),
        SessionEnd::Closed(Violation::Header(HeaderError::MajorMismatch { major: 3 }))
    ));
}

#[test]
fn hello_proto_major_mismatch_is_refused() {
    let server = SessionServer::start(Role::Provider, SessionConfig::default());
    let mut raw = RawClient::connect(&server.name, WAIT).unwrap();
    let payload = HelloRequest {
        proto_major: 3,
        ..hello(Role::Provider)
    }
    .encode();
    raw.send(&FrameHeader::request(opcode::HELLO, 40, 1), &payload, WAIT)
        .unwrap();
    let (reply, _) = read_error(&mut raw);
    assert_eq!(reply.status, i32::from(ResultCode::VersionMismatch));
    assert!(raw.expect_eof(WAIT));
    assert!(matches!(
        server.next_end(),
        SessionEnd::HelloRefused(ResultCode::VersionMismatch)
    ));
}

#[test]
fn non_increasing_request_id_is_refused_and_the_connection_continues() {
    let server = SessionServer::start(Role::Provider, SessionConfig::default());
    let mut raw = raw_after_hello(&server.name);
    raw.send(&FrameHeader::request(opcode::HEARTBEAT, 0, 1), &[], WAIT)
        .unwrap();
    let (reply, body) = read_error(&mut raw);
    assert_eq!(reply.status, i32::from(ResultCode::ProtocolError));
    assert!(body.message.contains("does not exceed"), "{}", body.message);
    raw.send(&FrameHeader::request(opcode::HEARTBEAT, 0, 5), &[], WAIT)
        .unwrap();
    let (ok, _) = raw.read_frame(WAIT).unwrap();
    assert_eq!(ok.status, 0);
    assert_eq!(ok.request_id, 5);
}

#[test]
fn hello_must_arrive_within_the_deadline() {
    let config = SessionConfig {
        hello_deadline: Duration::from_millis(100),
        ..SessionConfig::default()
    };
    let server = SessionServer::start(Role::Control, config);
    let mut raw = RawClient::connect(&server.name, WAIT).unwrap();
    let started = Instant::now();
    assert!(raw.expect_eof(LONG));
    assert!(started.elapsed() < LONG);
    assert!(matches!(server.next_end(), SessionEnd::HelloTimeout));
}

#[test]
fn hello_must_be_first() {
    let server = SessionServer::start(Role::Control, SessionConfig::default());
    let mut raw = RawClient::connect(&server.name, WAIT).unwrap();
    raw.send(&FrameHeader::request(opcode::GET_OVERVIEW, 0, 1), &[], WAIT)
        .unwrap();
    let (reply, _) = read_error(&mut raw);
    assert_eq!(reply.status, i32::from(ResultCode::ProtocolError));
    assert!(raw.expect_eof(WAIT));
    assert!(matches!(server.next_end(), SessionEnd::HelloMissing));
}

#[test]
fn three_protocol_errors_then_close() {
    let server = SessionServer::start(Role::Control, SessionConfig::default());
    let mut raw = raw_after_hello(&server.name);
    // Rule 4 (zero ID), rule 5 (wrong role), rule 6 (counted by the handler).
    raw.send(&FrameHeader::request(opcode::GET_OVERVIEW, 0, 0), &[], WAIT)
        .unwrap();
    let (reply, _) = read_error(&mut raw);
    assert_eq!(reply.status, i32::from(ResultCode::ProtocolError));
    raw.send(&FrameHeader::request(opcode::HEARTBEAT, 3, 2), b"abc", WAIT)
        .unwrap();
    let (reply, body) = read_error(&mut raw);
    assert_eq!(reply.status, i32::from(ResultCode::WrongRole));
    assert_eq!(body.kind, ErrorKind::UnsupportedOperation);
    raw.send(
        &FrameHeader::request(opcode::GET_OVERVIEW, 9, 3),
        b"malformed",
        WAIT,
    )
    .unwrap();
    let (reply, _) = read_error(&mut raw);
    assert_eq!(reply.status, i32::from(ResultCode::InvalidArgument));
    assert!(raw.expect_eof(WAIT));
    assert!(matches!(
        server.next_end(),
        SessionEnd::TooManyProtocolErrors
    ));
}

#[test]
fn unknown_opcode_and_second_hello_are_answered() {
    let server = SessionServer::start(Role::Provider, SessionConfig::default());
    let mut raw = raw_after_hello(&server.name);
    raw.send(&FrameHeader::request(0x0F00, 0, 2), &[], WAIT)
        .unwrap();
    let (reply, _) = read_error(&mut raw);
    assert_eq!(reply.status, i32::from(ResultCode::Unsupported));
    let payload = hello(Role::Provider).encode();
    raw.send(&FrameHeader::request(opcode::HELLO, 40, 3), &payload, WAIT)
        .unwrap();
    let (reply, _) = read_error(&mut raw);
    assert_eq!(reply.status, i32::from(ResultCode::ProtocolError));
    // Two errors so far: the connection is still open.
    raw.send(&FrameHeader::request(opcode::HEARTBEAT, 0, 4), &[], WAIT)
        .unwrap();
    assert_eq!(raw.read_frame(WAIT).unwrap().0.status, 0);
}

#[test]
fn hello_refusals_map_to_distinct_client_errors() {
    // Wrong role: a provider Hello on the control pipe.
    let server = SessionServer::start(Role::Control, SessionConfig::default());
    let error = ClientConnection::connect(&server.name, &hello(Role::Provider), WAIT).unwrap_err();
    assert!(
        matches!(error, ConnectError::WrongRole { body: Some(_) }),
        "{error:?}"
    );
    assert!(matches!(
        server.next_end(),
        SessionEnd::HelloRefused(ResultCode::WrongRole)
    ));

    // The broker's own refusal.
    let server = SessionServer::start_with(Role::Provider, SessionConfig::default(), |_| {
        Some(HelloRefusal {
            status: ResultCode::EmergencyStopLatched,
            body: ErrorBody::new(ErrorKind::EmergencyStopLatched, "", "latched"),
        })
    });
    let error = ClientConnection::connect(&server.name, &hello(Role::Provider), WAIT).unwrap_err();
    match error {
        ConnectError::EmergencyStopLatched { body: Some(body) } => {
            assert_eq!(body.kind, ErrorKind::EmergencyStopLatched);
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn version_mismatch_from_a_newer_broker() {
    let server = ScriptedServer::builder(Role::Control)
        .manual_hello()
        .start(|request| {
            let body = ErrorBody::new(ErrorKind::Unspecified, "", "v3").encode();
            let header = FrameHeader {
                major: 3,
                minor: 1,
                ..FrameHeader::response(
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
    let error =
        ClientConnection::connect(server.pipe_name(), &hello(Role::Control), WAIT).unwrap_err();
    assert!(
        matches!(
            error,
            ConnectError::VersionMismatch {
                broker_major: 3,
                broker_minor: 1
            }
        ),
        "{error:?}"
    );
}

#[test]
fn client_rejects_a_zero_session_id_and_an_inflated_minor() {
    for (session_id, minor) in [(0u64, 0u16), (1, 5)] {
        let response = HelloResponse {
            negotiated_minor: minor,
            max_payload: 1024,
            session_id,
            capabilities: 0,
            heartbeat_ms: 100,
            lease_ms: 350,
            broker_version: 0,
        };
        let server = ScriptedServer::builder(Role::Control)
            .manual_hello()
            .start(move |_| Action::ok(response.encode()))
            .unwrap();
        let error =
            ClientConnection::connect(server.pipe_name(), &hello(Role::Control), WAIT).unwrap_err();
        assert!(matches!(error, ConnectError::Protocol(_)), "{error:?}");
    }
}

#[test]
fn client_deadline_fires_and_poisons_the_connection() {
    let server = ScriptedServer::with_script(Role::Provider, vec![Action::NoReply]).unwrap();
    let (mut client, _) =
        ClientConnection::connect(server.pipe_name(), &hello(Role::Provider), WAIT).unwrap();
    let started = Instant::now();
    let error = client
        .request(opcode::HEARTBEAT, &[], Duration::from_millis(150))
        .unwrap_err();
    assert!(matches!(error, RequestError::Timeout), "{error:?}");
    assert!(started.elapsed() >= Duration::from_millis(140));
    assert!(started.elapsed() < LONG);
    assert!(client.is_poisoned());
    assert!(matches!(
        client.request(opcode::HEARTBEAT, &[], WAIT),
        Err(RequestError::Poisoned)
    ));
}

#[test]
fn client_detects_broken_responses() {
    type Check = fn(&RequestError) -> bool;
    let cases: Vec<(Action, Check)> = vec![
        (Action::CloseMidReply, |e| {
            matches!(e, RequestError::Disconnected)
        }),
        (Action::Close, |e| matches!(e, RequestError::Disconnected)),
        (
            Action::Raw(b"LCv1 not a frame at all, thirty-two!".to_vec()),
            |e| {
                matches!(
                    e,
                    RequestError::Protocol(ProtocolFault::Header(HeaderError::BadMagic))
                )
            },
        ),
        (
            Action::Reply {
                status: ResultCode::InvalidArgument,
                payload: vec![0; 2000],
            },
            |e| {
                matches!(
                    e,
                    RequestError::Protocol(ProtocolFault::ErrorBodyTooLarge { .. })
                )
            },
        ),
    ];
    for (action, expected) in cases {
        let server = ScriptedServer::with_script(Role::Provider, vec![action]).unwrap();
        let (mut client, _) =
            ClientConnection::connect(server.pipe_name(), &hello(Role::Provider), WAIT).unwrap();
        let error = client.request(opcode::HEARTBEAT, &[], WAIT).unwrap_err();
        assert!(expected(&error), "{error:?}");
        assert!(client.is_poisoned());
    }
}

#[test]
fn oversize_and_mismatched_response_headers_are_protocol_faults() {
    let server = ScriptedServer::start(Role::Provider, |request| {
        let header = FrameHeader::response(
            request.header.opcode,
            request.header.request_id,
            ResultCode::Ok,
            0,
        );
        let header = match request.header.opcode {
            // Claims more than the provider maximum.
            opcode::HEARTBEAT => FrameHeader {
                payload_len: 20 * 1024 + 1,
                ..header
            },
            // Wrong request ID.
            _ => FrameHeader {
                request_id: header.request_id + 7,
                ..header
            },
        };
        Action::Raw(header.encode().to_vec())
    })
    .unwrap();
    let (mut client, _) =
        ClientConnection::connect(server.pipe_name(), &hello(Role::Provider), WAIT).unwrap();
    let error = client.request(opcode::HEARTBEAT, &[], WAIT).unwrap_err();
    assert!(
        matches!(
            error,
            RequestError::Protocol(ProtocolFault::Header(HeaderError::PayloadTooLarge { .. }))
        ),
        "{error:?}"
    );
    let (mut client, _) =
        ClientConnection::connect(server.pipe_name(), &hello(Role::Provider), WAIT).unwrap();
    let error = client.request(opcode::SET_GAIN, &[0; 4], WAIT).unwrap_err();
    assert!(
        matches!(
            error,
            RequestError::Protocol(ProtocolFault::Header(HeaderError::ResponseMismatch))
        ),
        "{error:?}"
    );
}

#[test]
fn request_above_the_negotiated_maximum_is_not_sent() {
    let response = HelloResponse {
        negotiated_minor: 0,
        max_payload: 16,
        session_id: 1,
        capabilities: 0,
        heartbeat_ms: 100,
        lease_ms: 350,
        broker_version: 0,
    };
    let server = ScriptedServer::builder(Role::Control)
        .hello_response(response)
        .start(|_| Action::ok_empty())
        .unwrap();
    let (mut client, _) =
        ClientConnection::connect(server.pipe_name(), &hello(Role::Control), WAIT).unwrap();
    assert_eq!(client.max_payload(), 16);
    assert!(matches!(
        client.request(opcode::GET_OVERVIEW, &[0; 17], WAIT),
        Err(RequestError::PayloadTooLarge { len: 17, max: 16 })
    ));
    assert!(!client.is_poisoned());
    assert!(
        client
            .request(opcode::GET_OVERVIEW, &[0; 16], WAIT)
            .unwrap()
            .is_ok()
    );
    // Only Hello and the 16-byte request reached the server.
    let seen = server.wait_for_requests(2, WAIT);
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[1].payload.len(), 16);
}

#[test]
fn error_replies_do_not_poison() {
    let server = ScriptedServer::with_script(
        Role::Control,
        vec![
            Action::error(
                ResultCode::NotFound,
                ErrorKind::ProfileNotFound,
                "profileId",
                "gone",
            )
            .delayed(Duration::from_millis(20)),
            Action::ok(b"{}".to_vec()),
        ],
    )
    .unwrap();
    let (mut client, _) =
        ClientConnection::connect(server.pipe_name(), &hello(Role::Control), WAIT).unwrap();
    let reply = client.request(opcode::DELETE_PROFILE, b"{}", WAIT).unwrap();
    assert_eq!(reply.status, ResultCode::NotFound);
    let body = reply.error_body().unwrap().unwrap();
    assert_eq!(body.kind, ErrorKind::ProfileNotFound);
    assert_eq!(body.field, "profileId");
    assert!(!client.is_poisoned());
    let reply = client.request(opcode::GET_OVERVIEW, &[], WAIT).unwrap();
    assert!(reply.is_ok());
    assert!(reply.error_body().is_none());
}

#[test]
fn server_sees_eof_when_the_client_drops_mid_session() {
    let server = SessionServer::start(Role::Provider, SessionConfig::default());
    let (mut client, _) =
        ClientConnection::connect(&server.name, &hello(Role::Provider), WAIT).unwrap();
    client.request(opcode::HEARTBEAT, &[], WAIT).unwrap();
    drop(client);
    assert!(matches!(server.next_end(), SessionEnd::Disconnected));
}

#[test]
fn server_connection_can_be_cancelled_from_another_thread() {
    let server = SessionServer::start(Role::Provider, SessionConfig::default());
    let (_client, _) =
        ClientConnection::connect(&server.name, &hello(Role::Provider), WAIT).unwrap();
    // Wait until the session is blocked in next_request, then cancel it.
    let deadline = Instant::now() + WAIT;
    while server.cancellers.lock().unwrap().is_empty() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    std::thread::sleep(Duration::from_millis(50));
    for canceller in server.cancellers.lock().unwrap().iter() {
        canceller.cancel();
        assert!(canceller.is_cancelled());
    }
    assert!(matches!(server.next_end(), SessionEnd::Cancelled));
}

#[test]
fn accept_can_be_cancelled() {
    let name = name(Role::Control);
    let mut listener = Listener::bind_first(&name).unwrap();
    let cancel = CancelToken::new();
    let thread = {
        let cancel = cancel.clone();
        std::thread::spawn(move || {
            let result = listener.accept(&cancel);
            (listener, result.err())
        })
    };
    std::thread::sleep(Duration::from_millis(50));
    let started = Instant::now();
    cancel.cancel();
    let (listener, error) = thread.join().unwrap();
    assert!(matches!(error, Some(AcceptError::Cancelled)));
    assert!(started.elapsed() < WAIT);
    // Still listening after cancellation.
    assert!(pipe_exists(&name));
    drop(listener);
    assert!(!pipe_exists(&name));
}

#[test]
fn bind_first_is_a_single_instance_guard() {
    let name = name(Role::Control);
    assert!(!pipe_exists(&name));
    let first = Listener::bind_first(&name).unwrap();
    assert!(pipe_exists(&name));
    assert!(matches!(
        Listener::bind_first(&name),
        Err(BindError::AlreadyRunning)
    ));
    drop(first);
    let again = Listener::bind_first(&name).unwrap();
    assert_eq!(again.name(), &name);
}

#[test]
fn listener_keeps_accepting_up_to_the_cap_and_refuses_beyond_it() {
    let server = SessionServer::start(Role::Control, SessionConfig::default());
    let cap = Role::Control.max_connections() as usize;
    let mut clients = Vec::new();
    for index in 0..cap {
        let (mut client, response) =
            ClientConnection::connect(&server.name, &hello(Role::Control), WAIT)
                .unwrap_or_else(|e| panic!("client {index}: {e:?}"));
        assert_eq!(response.session_id, index as u64 + 1);
        client.request(opcode::GET_OVERVIEW, &[], WAIT).unwrap();
        clients.push(client);
    }
    // Every earlier connection is still usable.
    for client in &mut clients {
        assert!(
            client
                .request(opcode::GET_OVERVIEW, &[], WAIT)
                .unwrap()
                .is_ok()
        );
    }
    // Beyond the cap: accepted on the spare instance and refused with DeviceFull.
    let error = ClientConnection::connect(&server.name, &hello(Role::Control), WAIT).unwrap_err();
    assert!(
        matches!(error, ConnectError::ConnectionLimit { body: Some(_) }),
        "{error:?}"
    );
    assert!(matches!(
        server.next_end(),
        SessionEnd::HelloRefused(ResultCode::DeviceFull)
    ));
    // Freeing a slot admits a new client.
    clients.pop();
    assert!(matches!(server.next_end(), SessionEnd::Disconnected));
    let (_client, _) = ClientConnection::connect(&server.name, &hello(Role::Control), WAIT)
        .expect("a freed slot is reusable");
}

#[test]
fn server_reports_the_client_image_path() {
    let name = name(Role::Provider);
    let mut listener = Listener::bind_first(&name).unwrap();
    let client = std::thread::spawn({
        let name = name.clone();
        move || RawClient::connect(&name, WAIT).unwrap()
    });
    let connection = listener.accept(&CancelToken::new()).unwrap();
    let _client = client.join().unwrap();
    assert_eq!(connection.client_process_id().unwrap(), std::process::id());
    let path = connection.client_image_path().unwrap();
    let expected = std::env::current_exe().unwrap();
    assert_eq!(
        std::fs::canonicalize(&path).unwrap(),
        std::fs::canonicalize(&expected).unwrap()
    );
}

/// Automated proof that the pipe ACL is not weakened: owner is the current
/// user, the DACL is present and protected, and its only ACE allows the
/// current user.
#[test]
fn pipe_security_descriptor_grants_only_the_current_user() {
    const FILE_ALL_ACCESS: u32 = 0x001F_01FF;
    const GENERIC_ALL: u32 = 0x1000_0000;
    let user = UserSid::current().unwrap();
    let name = name(Role::Control);
    let listener = Listener::bind_first(&name).unwrap();
    let raw = RawClient::connect(&name, WAIT).unwrap();
    let from_server = listener.security_report().unwrap().unwrap();
    let from_client = raw.security_report().unwrap();
    for report in [&from_server, &from_client] {
        assert_eq!(report.owner, user);
        assert!(report.dacl_present);
        assert!(report.dacl_protected);
        assert_eq!(report.aces.len(), 1, "{report:?}");
        let ace = &report.aces[0];
        assert_eq!(ace.ace_type, 0, "access-allowed ACE");
        assert_eq!(ace.flags, 0, "not inherited");
        assert_eq!(ace.sid.as_ref(), Some(&user));
        assert!(
            ace.mask == FILE_ALL_ACCESS || ace.mask == GENERIC_ALL,
            "{:#x}",
            ace.mask
        );
    }
    assert!(raw.owner_is_current_user().unwrap());
}

#[test]
fn owner_check_passes_for_a_same_user_pipe() {
    let server = ScriptedServer::start(Role::Control, |_| Action::ok_empty()).unwrap();
    let (client, _) =
        ClientConnection::connect(server.pipe_name(), &hello(Role::Control), WAIT).unwrap();
    let report = client.server_security().unwrap();
    assert_eq!(report.owner, UserSid::current().unwrap());
}

#[test]
fn missing_pipe_is_not_found_immediately() {
    let name = name(Role::Provider);
    let started = Instant::now();
    let error = ClientConnection::connect(&name, &hello(Role::Provider), LONG).unwrap_err();
    assert!(matches!(error, ConnectError::NotFound), "{error:?}");
    assert!(started.elapsed() < WAIT);
}

#[test]
fn scripted_server_records_requests_and_stops_cleanly() {
    let server = ScriptedServer::start(Role::Provider, |request| {
        Action::ok(request.payload.clone())
    })
    .unwrap();
    let (mut client, response) =
        ClientConnection::connect(server.pipe_name(), &hello(Role::Provider), WAIT).unwrap();
    assert_eq!(response.session_id, 1);
    let reply = client
        .request(opcode::SET_GAIN, &[1, 2, 3, 4], WAIT)
        .unwrap();
    assert_eq!(reply.payload, [1, 2, 3, 4]);
    let seen = server.requests();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0].header.opcode, opcode::HELLO);
    assert_eq!(
        HelloRequest::decode(&seen[0].payload).unwrap(),
        hello(Role::Provider)
    );
    assert_eq!(seen[1].header.opcode, opcode::SET_GAIN);
    assert_eq!(server.connections(), 1);
    let name = server.pipe_name().clone();
    server.stop();
    assert!(!pipe_exists(&name));
    assert!(matches!(
        client.request(opcode::SET_GAIN, &[0; 4], WAIT),
        Err(RequestError::Disconnected)
    ));
}

#[test]
fn opcode_violations_carry_the_header() {
    let violation = Violation::Opcode {
        header: FrameHeader::request(opcode::HEARTBEAT, 0, 1),
        error: OpcodeError::WrongRole,
    };
    assert!(violation.to_string().contains("0x0003"));
    let _ = RawReadError::Timeout;
}
