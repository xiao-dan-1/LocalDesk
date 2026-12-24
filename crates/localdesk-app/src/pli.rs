use localdesk_proto::ControlMsg;

// Keep the existing control message interoperable with older peers. Only a
// confirmed failure has a stream index that the sender can check for repair.
const FAILED_STREAM: &str = "failed video stream ";
pub(crate) const PLI_MIN_INTERVAL: std::time::Duration = std::time::Duration::from_millis(250);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PliOrigin {
    User,
    Recovery,
    FailedStream(u64),
}

impl PliOrigin {
    pub(crate) fn from_wire(reason: &str) -> Self {
        if reason.starts_with("user ") {
            Self::User
        } else if let Some(i) = reason.strip_prefix(FAILED_STREAM).and_then(|s| s.parse().ok()) {
            Self::FailedStream(i)
        } else {
            Self::Recovery
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum PliRequest {
    UserKey,
    UserShortcut,
    ReorderStall,
    FailedStream(u64),
    DecoderError,
    SimulatedLoss,
    DecodeError,
}

impl PliRequest {
    pub(crate) fn message(self) -> ControlMsg {
        let reason = match self {
            Self::UserKey => "user key K",
            Self::UserShortcut => "user Ctrl+Shift+K",
            Self::ReorderStall => "video reorder stall",
            Self::FailedStream(i) => return ControlMsg::RequestKeyframe {
                reason: format!("{FAILED_STREAM}{i}"),
            },
            Self::DecoderError => "decoder error",
            Self::SimulatedLoss => "simulated packet loss",
            Self::DecodeError => "decode error",
        };
        ControlMsg::RequestKeyframe {
            reason: reason.into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn origins_round_trip_and_accept_legacy_user_reasons() {
        use PliOrigin::{Recovery, User};
        use PliRequest::*;
        for (request, expected) in [
            (UserKey, User),
            (UserShortcut, User),
            (ReorderStall, Recovery),
            (FailedStream(42), PliOrigin::FailedStream(42)),
            (DecoderError, Recovery),
            (SimulatedLoss, Recovery),
            (DecodeError, Recovery),
        ] {
            let ControlMsg::RequestKeyframe { reason } = request.message() else {
                panic!()
            };
            assert_eq!(PliOrigin::from_wire(&reason), expected);
        }
        assert_eq!(PliOrigin::from_wire("user older shortcut"), User);
        for reason in ["user", "not user request", "", "decoder error", "failed video stream ?"] {
            assert_eq!(PliOrigin::from_wire(reason), Recovery);
        }
    }
}
