//! Typed protocol errors for Rabbit (`SPECS.md` §4.4).
//!
//! Each variant corresponds to a canonical 3-digit status code. Every
//! error converts into a wire [`Frame`] suitable for returning to the
//! peer, with optional `(Lane, Txn)` correlation.

use super::frame::Frame;

/// Protocol-level errors that map to Rabbit v0.3.0 status codes.
#[derive(Debug, Clone, thiserror::Error)]
pub enum ProtocolError {
    /// 400 — Malformed frame or invalid request.
    #[error("400 BAD REQUEST: {0}")]
    BadRequest(String),

    /// 403 — Operation not permitted.
    #[error("403 FORBIDDEN: {0}")]
    Forbidden(String),

    /// 404 — Selector or route not found.
    #[error("404 NOT FOUND: {0}")]
    Missing(String),

    /// 406 — Requested Accept-View unavailable for selector.
    #[error("406 NOT ACCEPTABLE: {0}")]
    NotAcceptable(String),

    /// 408 — Operation timed out.
    #[error("408 TIMEOUT: {0}")]
    Timeout(String),

    /// 409 — Lane sequence number out of order.
    #[error("409 OUT-OF-ORDER: expected {expected}")]
    OutOfOrder {
        /// The sequence number the receiver expected.
        expected: u64,
    },

    /// 409 — State conflict (Idem mismatch, duplicate subscription, stale revision).
    #[error("409 CONFLICT: {0}")]
    Conflict(String),

    /// 412 — Precondition failed.
    #[error("412 PRECONDITION FAIL: {0}")]
    PreconditionFailed(String),

    /// 413 — Frame, header block, body, or selector exceeds receiver bounds.
    #[error("413 PAYLOAD TOO LARGE: {0}")]
    PayloadTooLarge(String),

    /// 429 — Rate limit or credit budget exceeded.
    #[error("429 FLOW-LIMIT: {0}")]
    FlowLimit(String),

    /// 431 — Invalid HELLO frame, version, capability, or channel binding.
    #[error("431 BAD-HELLO: {0}")]
    BadHello(String),

    /// 440 — Authentication required.
    #[error("440 AUTH-REQUIRED: {0}")]
    AuthRequired(String),

    /// 499 — Operation canceled before completion.
    #[error("499 CANCELED: {0}")]
    Canceled(String),

    /// 500 — Internal server or handler failure.
    #[error("500 INTERNAL ERROR: {0}")]
    InternalError(String),

    /// 501 — Unrecognized extension verb.
    #[error("501 NOT IMPLEMENTED: {0}")]
    NotImplemented(String),

    /// 503 — Burrow is busy or temporarily unavailable.
    #[error("503 BUSY: {0}")]
    Busy(String),

    /// 507 — Bounded lane or subscription table full.
    #[error("507 CAPACITY: {0}")]
    Capacity(String),
}

impl ProtocolError {
    /// Return the numeric status code for this error.
    pub fn status_code(&self) -> u16 {
        match self {
            Self::BadRequest(_) => 400,
            Self::Forbidden(_) => 403,
            Self::Missing(_) => 404,
            Self::NotAcceptable(_) => 406,
            Self::Timeout(_) => 408,
            Self::OutOfOrder { .. } | Self::Conflict(_) => 409,
            Self::PreconditionFailed(_) => 412,
            Self::PayloadTooLarge(_) => 413,
            Self::FlowLimit(_) => 429,
            Self::BadHello(_) => 431,
            Self::AuthRequired(_) => 440,
            Self::Canceled(_) => 499,
            Self::InternalError(_) => 500,
            Self::NotImplemented(_) => 501,
            Self::Busy(_) => 503,
            Self::Capacity(_) => 507,
        }
    }

    /// Return the canonical status label (e.g. `"BAD REQUEST"`, `"NOT FOUND"`).
    pub fn status_label(&self) -> &'static str {
        match self {
            Self::BadRequest(_) => "BAD REQUEST",
            Self::Forbidden(_) => "FORBIDDEN",
            Self::Missing(_) => "NOT FOUND",
            Self::NotAcceptable(_) => "NOT ACCEPTABLE",
            Self::Timeout(_) => "TIMEOUT",
            Self::OutOfOrder { .. } => "OUT-OF-ORDER",
            Self::Conflict(_) => "CONFLICT",
            Self::PreconditionFailed(_) => "PRECONDITION FAIL",
            Self::PayloadTooLarge(_) => "PAYLOAD TOO LARGE",
            Self::FlowLimit(_) => "FLOW-LIMIT",
            Self::BadHello(_) => "BAD-HELLO",
            Self::AuthRequired(_) => "AUTH-REQUIRED",
            Self::Canceled(_) => "CANCELED",
            Self::InternalError(_) => "INTERNAL ERROR",
            Self::NotImplemented(_) => "NOT IMPLEMENTED",
            Self::Busy(_) => "BUSY",
            Self::Capacity(_) => "CAPACITY",
        }
    }

    /// Extract the human-readable detail message.
    pub fn detail(&self) -> String {
        match self {
            Self::BadRequest(s)
            | Self::Forbidden(s)
            | Self::Missing(s)
            | Self::NotAcceptable(s)
            | Self::Timeout(s)
            | Self::Conflict(s)
            | Self::PreconditionFailed(s)
            | Self::PayloadTooLarge(s)
            | Self::FlowLimit(s)
            | Self::BadHello(s)
            | Self::AuthRequired(s)
            | Self::Canceled(s)
            | Self::InternalError(s)
            | Self::NotImplemented(s)
            | Self::Busy(s)
            | Self::Capacity(s) => s.clone(),
            Self::OutOfOrder { expected } => format!("expected seq {}", expected),
        }
    }

    /// Convert this error into a response frame echoing `Lane` and `Txn`
    /// from the triggering request when present.
    pub fn to_frame_correlated(&self, lane: Option<&str>, txn: Option<&str>) -> Frame {
        let mut frame: Frame = self.clone().into();
        if let Some(l) = lane {
            if !l.is_empty() {
                frame.set_header("Lane", l);
            }
        }
        if let Some(t) = txn {
            if !t.is_empty() {
                frame.set_header("Txn", t);
            }
        }
        frame
    }
}

impl From<ProtocolError> for Frame {
    /// Convert a protocol error into a response frame suitable for
    /// sending back to the peer.
    fn from(err: ProtocolError) -> Frame {
        let verb = format!("{} {}", err.status_code(), err.status_label());
        let mut frame = Frame::new(verb);

        // For OUT-OF-ORDER, include the Expected header.
        if let ProtocolError::OutOfOrder { expected } = &err {
            frame.set_header("Expected", expected.to_string());
        }

        let detail = err.detail();
        if !detail.is_empty() {
            frame.set_body(detail);
        }

        frame
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_to_frame_bad_request() {
        let err = ProtocolError::BadRequest("missing Lane header".into());
        let frame: Frame = err.into();
        assert_eq!(frame.verb, "400");
        assert_eq!(frame.args, vec!["BAD", "REQUEST"]);
        assert_eq!(frame.body.as_deref(), Some("missing Lane header"));
    }

    #[test]
    fn error_to_frame_missing() {
        let err = ProtocolError::Missing("/0/nonexistent".into());
        let frame: Frame = err.into();
        assert_eq!(frame.verb, "404");
        assert_eq!(frame.args, vec!["NOT", "FOUND"]);
        assert_eq!(frame.body.as_deref(), Some("/0/nonexistent"));
    }

    #[test]
    fn error_to_frame_out_of_order() {
        let err = ProtocolError::OutOfOrder { expected: 42 };
        let frame: Frame = err.into();
        assert_eq!(frame.verb, "409");
        assert_eq!(frame.args, vec!["OUT-OF-ORDER"]);
        assert_eq!(frame.header("Expected"), Some("42"));
        assert_eq!(frame.body.as_deref(), Some("expected seq 42"));
    }

    #[test]
    fn error_to_frame_correlated() {
        let err = ProtocolError::NotImplemented("unknown verb FOO".into());
        let frame = err.to_frame_correlated(Some("3"), Some("T-9"));
        assert_eq!(frame.verb, "501");
        assert_eq!(frame.args, vec!["NOT", "IMPLEMENTED"]);
        assert_eq!(frame.header("Lane"), Some("3"));
        assert_eq!(frame.header("Txn"), Some("T-9"));
    }

    #[test]
    fn error_to_frame_round_trip() {
        let err = ProtocolError::Forbidden("publish not granted".into());
        let frame: Frame = err.into();
        let wire = frame.serialize();
        let parsed = Frame::parse(&wire).unwrap();
        assert_eq!(parsed.verb, "403");
        assert!(parsed.args.contains(&"FORBIDDEN".to_string()));
    }

    #[test]
    fn all_status_codes() {
        let errors: Vec<ProtocolError> = vec![
            ProtocolError::BadRequest("a".into()),
            ProtocolError::Forbidden("b".into()),
            ProtocolError::Missing("c".into()),
            ProtocolError::NotAcceptable("d".into()),
            ProtocolError::Timeout("e".into()),
            ProtocolError::OutOfOrder { expected: 1 },
            ProtocolError::Conflict("f".into()),
            ProtocolError::PreconditionFailed("g".into()),
            ProtocolError::PayloadTooLarge("h".into()),
            ProtocolError::FlowLimit("i".into()),
            ProtocolError::BadHello("j".into()),
            ProtocolError::AuthRequired("k".into()),
            ProtocolError::Canceled("l".into()),
            ProtocolError::InternalError("m".into()),
            ProtocolError::NotImplemented("n".into()),
            ProtocolError::Busy("o".into()),
            ProtocolError::Capacity("p".into()),
        ];
        let expected_codes = [
            400, 403, 404, 406, 408, 409, 409, 412, 413, 429, 431, 440, 499, 500, 501, 503, 507,
        ];
        for (err, code) in errors.into_iter().zip(expected_codes) {
            assert_eq!(err.status_code(), code);
            let frame: Frame = err.into();
            let wire = frame.serialize();
            let parsed = Frame::parse(&wire).unwrap();
            assert_eq!(parsed.verb, code.to_string());
        }
    }

    #[test]
    fn error_display() {
        let err = ProtocolError::FlowLimit("lane 3 exhausted".into());
        let msg = format!("{}", err);
        assert!(msg.contains("429"));
        assert!(msg.contains("lane 3 exhausted"));
    }
}
