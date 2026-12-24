use std::future::pending;
use std::time::Duration;

use tokio::time::{sleep_until, Instant};

pub(crate) const SETTLE_ECHO_DELAY: Duration = Duration::from_millis(18);

pub(crate) async fn wait_until(deadline: Option<Instant>) {
    match deadline {
        // A confirmed failure is already due. Keep select's branch priority
        // without waiting for the next timer tick.
        Some(at) if at <= Instant::now() => {}
        Some(at) => sleep_until(at).await,
        None => pending().await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::Future;
    use std::task::{Context, Waker};

    #[test]
    fn due_deadline_is_ready_without_a_timer_driver() {
        let mut wait = std::pin::pin!(wait_until(Some(Instant::now())));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(wait.as_mut().poll(&mut cx).is_ready());
    }

    #[test]
    fn no_deadline_stays_pending_without_a_timer_driver() {
        let mut wait = std::pin::pin!(wait_until(None));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(wait.as_mut().poll(&mut cx).is_pending());
    }

    #[tokio::test]
    async fn an_armed_wait_completes_at_or_after_its_target() {
        let at = Instant::now() + SETTLE_ECHO_DELAY;
        tokio::time::timeout(Duration::from_secs(1), wait_until(Some(at)))
            .await
            .expect("armed deadline did not fire");
        assert!(Instant::now() >= at);
    }
}
