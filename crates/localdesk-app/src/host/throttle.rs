pub(super) struct PliThrottle {
    last_accepted: Option<Instant>,
    min_interval: Duration,
    deferred_failure: Option<u64>,
}

impl PliThrottle {
    pub(super) fn new(min_interval: Duration) -> Self {
        Self {
            last_accepted: None,
            min_interval,
            deferred_failure: None,
        }
    }

    pub(super) fn allow(&mut self, origin: PliOrigin, now: Instant) -> bool {
        if origin == PliOrigin::User
            || self
                .last_accepted
                .is_none_or(|prev| now.duration_since(prev) >= self.min_interval)
        {
            self.last_accepted = Some(now);
            self.deferred_failure = None;
            true
        } else {
            if let PliOrigin::FailedStream(index) = origin {
                self.deferred_failure = Some(self.deferred_failure.map_or(index, |i| i.max(index)));
            }
            false
        }
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        self.deferred_failure?;
        Some(self.last_accepted? + self.min_interval)
    }

    pub(super) fn retry_due(&mut self, now: Instant, last_idr: u64) -> bool {
        if !self.deadline().is_some_and(|at| now >= at) {
            return false;
        }
        // A newer IDR repairs every older failure. Receiving an IDR on the
        // failed stream itself is impossible, so equality still needs repair.
        self.deferred_failure.take().is_some_and(|i| last_idr <= i)
            && self.allow(PliOrigin::Recovery, now)
    }
}

