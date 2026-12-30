use localdesk_proto::ControlMsg;
use std::time::Instant;

// Keep the existing control message interoperable with older peers. A
// numbered request identifies the last unusable QUIC stream, not a capture seq.
const FAILED_STREAM: &str = "failed video stream ";
pub const PLI_MIN_INTERVAL: std::time::Duration = std::time::Duration::from_millis(250);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PliOrigin {
    User,
    Recovery,
    FailedStream(u64),
}

impl PliOrigin {
    pub fn from_wire(reason: &str) -> Self {
        if reason.starts_with("user ") {
            Self::User
        } else if let Some(i) = reason
            .strip_prefix(FAILED_STREAM)
            .and_then(|s| s.parse().ok())
        {
            Self::FailedStream(i)
        } else {
            Self::Recovery
        }
    }
}

#[derive(Clone, Copy)]
pub enum PliRequest {
    UserKey,
    UserShortcut,
    ReorderStall,
    FailedStream(u64),
    SimulatedLoss,
    DecodeError,
}

impl PliRequest {
    pub fn message(self) -> ControlMsg {
        let reason = match self {
            Self::UserKey => "user key K",
            Self::UserShortcut => "user Ctrl+Shift+K",
            Self::ReorderStall => "video reorder stall",
            Self::FailedStream(i) => {
                return ControlMsg::RequestKeyframe {
                    reason: format!("{FAILED_STREAM}{i}"),
                }
            }
            Self::SimulatedLoss => "simulated packet loss",
            Self::DecodeError => "decode error",
        };
        ControlMsg::RequestKeyframe {
            reason: reason.into(),
        }
    }
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Admission {
    Send,
    Deferred,
    Satisfied,
}

/// Per-session admission. A deadline never slides on repeated requests.
/// The watermark is a QUIC stream index, never a capture sequence number.
#[derive(Default)]
pub struct PliThrottle {
    last: Option<Instant>,
    pending: Option<u64>,
}

impl PliThrottle {
    pub fn admit(&mut self, origin: PliOrigin, now: Instant, last_idr: u64) -> Admission {
        let through = match origin {
            PliOrigin::User => return self.accept(now),
            PliOrigin::FailedStream(i) if last_idr > i => return Admission::Satisfied,
            PliOrigin::FailedStream(i) => i,
            PliOrigin::Recovery => last_idr,
        };
        if self.last.is_some_and(|t| now < t + PLI_MIN_INTERVAL) {
            self.pending = Some(self.pending.map_or(through, |old| old.max(through)));
            Admission::Deferred
        } else {
            self.accept(now)
        }
    }

    fn accept(&mut self, now: Instant) -> Admission {
        self.last = Some(now);
        self.pending = None;
        Admission::Send
    }

    pub fn deadline(&self) -> Option<Instant> {
        self.pending?;
        Some(self.last? + PLI_MIN_INTERVAL)
    }

    pub fn retry_due(&mut self, now: Instant, last_idr: u64) -> bool {
        if !self.deadline().is_some_and(|at| now >= at) {
            return false;
        }
        if self.pending.take().is_some_and(|i| last_idr <= i) {
            self.accept(now);
            return true;
        }
        false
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
            (SimulatedLoss, Recovery),
            (DecodeError, Recovery),
        ] {
            let ControlMsg::RequestKeyframe { reason } = request.message() else {
                panic!()
            };
            assert_eq!(PliOrigin::from_wire(&reason), expected);
        }
        assert_eq!(PliOrigin::from_wire("user older shortcut"), User);
        for reason in [
            "user",
            "not user request",
            "",
            "decoder error",
            "failed video stream ?",
        ] {
            assert_eq!(PliOrigin::from_wire(reason), Recovery);
        }
    }
}

#[cfg(test)]
#[test]
fn pbt_repair_deadline() {
    crate::pbt::check(|c| {
        let mut throttle = PliThrottle::default();
        let t = Instant::now();
        let index = c.at(0) % 10000;
        assert_eq!(throttle.admit(PliOrigin::Recovery, t, 0), Admission::Send);
        for &n in &c.0 {
            assert_eq!(
                throttle.admit(PliOrigin::FailedStream(n % 10000), t, 0),
                Admission::Deferred
            );
            assert_eq!(throttle.deadline(), Some(t + PLI_MIN_INTERVAL));
        }
        let max = c.0.iter().map(|x| x % 10000).max();
        assert_eq!(
            throttle.retry_due(t + PLI_MIN_INTERVAL, index),
            max.is_some_and(|m| index <= m)
        );
        assert!(throttle.deadline().is_none());
    });
}
