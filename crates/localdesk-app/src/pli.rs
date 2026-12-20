use localdesk_proto::ControlMsg;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PliOrigin {
    User,
    Recovery,
}

impl PliOrigin {
    pub(crate) fn from_wire(reason: &str) -> Self {
        if reason.starts_with("user ") {
            Self::User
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
        for reason in ["user", "not user request", "", "decoder error"] {
            assert_eq!(PliOrigin::from_wire(reason), Recovery);
        }
    }
}
