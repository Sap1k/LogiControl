// SPDX-License-Identifier: GPL-3.0-or-later

//! What a control request is answered with, and how a typed result or a
//! request that does not decode becomes that answer.

use crate::failure::Failure;
use logicontrol_protocol::control::{ControlCodecError, ControlRequest};
use logicontrol_protocol::ipc::{ErrorKind, ResultCode};

/// The answer to one control request.
#[derive(Debug, Eq, PartialEq)]
pub(super) enum Reply {
    /// A successful reply with this payload.
    Payload(Vec<u8>),
    /// A refused request.
    Error(Failure),
    /// A payload that does not decode (a counted protocol error).
    Malformed(Failure),
    /// An empty successful reply, after which the host is asked to shut down
    /// with this reason.
    Shutdown(String),
}

/// The reply to a request of type `R`: its response encoded the way `R`
/// defines, or the failure.
pub(super) fn answer<R: ControlRequest>(result: Result<R::Response, Failure>) -> Reply {
    match result.map(|response| R::encode_response(&response)) {
        Ok(Ok(payload)) => Reply::Payload(payload),
        Ok(Err(error)) => Reply::Error(Failure::internal(format!(
            "cannot encode the reply: {error}"
        ))),
        Err(failure) => Reply::Error(failure),
    }
}

/// The reply to a request that did not decode.
///
/// - An unknown opcode is `Unsupported` / `UnsupportedOperation` (not counted).
/// - A payload on a request without a body, or JSON that does not decode,
///   is `InvalidArgument` / `MalformedRequest` (counted).
pub(super) fn refusal(error: ControlCodecError) -> Reply {
    match error {
        ControlCodecError::UnknownOpcode(_) => Reply::Error(Failure::new(
            ResultCode::Unsupported,
            ErrorKind::UnsupportedOperation,
            "",
            error.to_string(),
        )),
        ControlCodecError::UnexpectedPayload => {
            Reply::Malformed(Failure::malformed(error.to_string()))
        }
        ControlCodecError::Json(error) => {
            Reply::Malformed(Failure::malformed(format!("invalid JSON request: {error}")))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use logicontrol_protocol::control::{
        AnyControlRequest, ForceTestLease, SelectWheelRequest, SetForceTest,
    };
    use logicontrol_protocol::ipc::opcode;

    fn refused(op: u16, payload: &[u8]) -> Reply {
        match AnyControlRequest::decode(op, payload) {
            Ok(request) => panic!("decoded {request:?}"),
            Err(error) => refusal(error),
        }
    }

    /// The exact refusals clients have always seen: code, kind, field and text.
    #[test]
    fn undecodable_requests_are_refused_as_before() {
        assert_eq!(
            refused(0x01FF, &[]),
            Reply::Error(Failure::new(
                ResultCode::Unsupported,
                ErrorKind::UnsupportedOperation,
                "",
                "opcode 0x01ff is not supported",
            ))
        );
        assert_eq!(
            refused(opcode::GET_BROKER_INFO, b"{}"),
            Reply::Malformed(Failure::new(
                ResultCode::InvalidArgument,
                ErrorKind::MalformedRequest,
                "",
                "this request takes no payload",
            ))
        );
        let expected = serde_json::from_slice::<SelectWheelRequest>(b"{")
            .err()
            .map(|error| format!("invalid JSON request: {error}"));
        match refused(opcode::SELECT_WHEEL, b"{") {
            Reply::Malformed(failure) => {
                assert_eq!(failure.code, ResultCode::InvalidArgument);
                assert_eq!(failure.kind, ErrorKind::MalformedRequest);
                assert_eq!(failure.field, "");
                assert_eq!(Some(failure.message), expected);
            }
            other => panic!("{other:?}"),
        }
        match refused(opcode::SELECT_WHEEL, &[]) {
            Reply::Malformed(failure) => {
                assert!(failure.message.starts_with("invalid JSON request: EOF"))
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn answers_encode_the_typed_response() {
        assert_eq!(
            answer::<SetForceTest>(Ok(ForceTestLease { lease_ms: 350 })),
            Reply::Payload(br#"{"leaseMs":350}"#.to_vec())
        );
        let failure = Failure::internal("x");
        assert_eq!(
            answer::<SetForceTest>(Err(failure.clone())),
            Reply::Error(failure)
        );
    }
}
