//! Per-host pairing budgets. All windows use monotonic time supplied by the caller.
use std::{
    collections::{HashMap, VecDeque},
    hint::black_box,
    net::IpAddr,
    sync::{Mutex, MutexGuard},
    time::{Duration, Instant},
};

pub(crate) fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let mut diff = a.len() ^ b.len();
    for i in 0..a.len().max(b.len()) {
        let x = a.get(i).copied().unwrap_or_default();
        let y = b.get(i).copied().unwrap_or_default();
        diff |= black_box(usize::from(x ^ y));
    }
    black_box(diff) == 0
}

pub(crate) fn canonical_ip(ip: IpAddr) -> IpAddr {
    ip.to_canonical()
}

#[derive(Clone, Copy, Debug)]
pub struct AuthLimitConfig {
    pub max_concurrent_handshakes: usize,
    pub admission_window: Duration,
    pub source_admission_limit: usize,
    pub failure_window: Duration,
    pub source_failure_limit: usize,
    pub target_failure_limit: usize,
    pub base_cooldown: Duration,
    pub max_cooldown: Duration,
    pub max_tracked_sources: usize,
}

impl Default for AuthLimitConfig {
    fn default() -> Self {
        Self {
            max_concurrent_handshakes: 16,
            admission_window: Duration::from_secs(60),
            source_admission_limit: 60,
            failure_window: Duration::from_secs(900),
            source_failure_limit: 5,
            target_failure_limit: 15,
            base_cooldown: Duration::from_secs(30),
            max_cooldown: Duration::from_secs(900),
            max_tracked_sources: 4096,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum AuthDecision {
    Accepted,
    Rejected,
    RateLimited { retry_after: Duration },
}

#[derive(Default)]
struct Failures {
    recent: VecDeque<Instant>,
    cooldown: Duration,
}

impl Failures {
    fn retry(&self, now: Instant) -> Duration {
        self.recent.back().map_or(Duration::ZERO, |&last| {
            self.cooldown
                .saturating_sub(now.saturating_duration_since(last))
        })
    }

    fn record(&mut self, now: Instant, limit: usize, cfg: &AuthLimitConfig) {
        // A retry exactly at release is immediate even when the cooldown spans the window.
        let escalating = !self.cooldown.is_zero()
            && self
                .recent
                .back()
                .is_some_and(|&last| {
                    let elapsed = now.saturating_duration_since(last);
                    elapsed < cfg.failure_window || elapsed <= self.cooldown
                });
        expire(&mut self.recent, now, cfg.failure_window);
        if self.recent.len() >= limit {
            self.recent.pop_front();
        }
        self.recent.push_back(now);
        self.cooldown = if escalating {
            self.cooldown.saturating_mul(2).min(cfg.max_cooldown)
        } else if self.recent.len() >= limit {
            cfg.base_cooldown
        } else {
            Duration::ZERO
        };
    }
}

fn expire(times: &mut VecDeque<Instant>, now: Instant, window: Duration) {
    while times
        .front()
        .is_some_and(|&t| now.saturating_duration_since(t) >= window)
    {
        times.pop_front();
    }
}

#[derive(Default)]
struct Source {
    admissions: VecDeque<Instant>,
    failures: Failures,
}

impl Source {
    fn eviction_key(&self, now: Instant, cfg: &AuthLimitConfig) -> (bool, Option<Instant>) {
        let last = self
            .admissions
            .back()
            .max(self.failures.recent.back())
            .copied();
        let active = self
            .admissions
            .back()
            .is_some_and(|&t| now.saturating_duration_since(t) < cfg.admission_window)
            || self
                .failures
                .recent
                .back()
                .is_some_and(|&t| now.saturating_duration_since(t) < cfg.failure_window)
            || !self.failures.retry(now).is_zero();
        (active, last)
    }

    fn budget(&mut self, now: Instant, cfg: &AuthLimitConfig) -> Result<(), Duration> {
        expire(&mut self.admissions, now, cfg.admission_window);
        if self.admissions.len() >= cfg.source_admission_limit {
            if let Some(&first) = self.admissions.front() {
                return Err(cfg
                    .admission_window
                    .saturating_sub(now.saturating_duration_since(first)));
            }
        }
        Ok(())
    }
}

#[derive(Default)]
struct State {
    sources: HashMap<IpAddr, Source>,
    target: Failures,
}

impl State {
    fn source(&mut self, ip: IpAddr, now: Instant, cfg: &AuthLimitConfig) -> &mut Source {
        let ip = canonical_ip(ip);
        if self.sources.len() >= cfg.max_tracked_sources && !self.sources.contains_key(&ip) {
            if let Some((&old, _)) = self
                .sources
                .iter()
                .min_by_key(|(_, s)| s.eviction_key(now, cfg))
            {
                self.sources.remove(&old);
            }
        }
        self.sources.entry(ip).or_default()
    }
}

pub(crate) struct PairingAuthLimiter {
    config: AuthLimitConfig,
    state: Mutex<State>,
}

impl PairingAuthLimiter {
    pub(crate) fn new(config: AuthLimitConfig) -> Self {
        Self {
            config,
            state: Mutex::default(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn admit_connection(&self, ip: IpAddr, now: Instant) -> Result<(), Duration> {
        let mut state = self.lock();
        let source = state.source(ip, now, &self.config);
        source.budget(now, &self.config)?;
        let retry = source.failures.retry(now);
        if !retry.is_zero() {
            return Err(retry);
        }
        source.admissions.push_back(now);
        Ok(())
    }

    // A transport refusal cannot carry a pairing Reject. Only reserve a reply
    // if this is a cooldown AND the same sliding admission budget has room.
    pub(crate) fn reserve_rejection(&self, ip: IpAddr, now: Instant) -> Option<Duration> {
        let mut state = self.lock();
        let target = state.target.retry(now);
        let source = state.sources.get_mut(&canonical_ip(ip))?;
        source.budget(now, &self.config).ok()?;
        let retry = source.failures.retry(now);
        if retry.is_zero() {
            return None;
        }
        source.admissions.push_back(now);
        Some(retry.max(target))
    }

    pub(crate) fn verify_token(
        &self,
        ip: IpAddr,
        now: Instant,
        verify: impl FnOnce() -> bool,
    ) -> AuthDecision {
        // Serialize the check, comparison and charge. Concurrent Hellos cannot
        // all spend the final attempt. No I/O or await under this lock.
        let mut state = self.lock();
        let target = state.target.retry(now);
        let source = state.source(ip, now, &self.config);
        let retry_after = target.max(source.failures.retry(now));
        if !retry_after.is_zero() {
            return AuthDecision::RateLimited { retry_after };
        }
        if verify() {
            source.failures = Failures::default();
            return AuthDecision::Accepted;
        }
        source
            .failures
            .record(now, self.config.source_failure_limit, &self.config);
        state
            .target
            .record(now, self.config.target_failure_limit, &self.config);
        AuthDecision::Rejected
    }

    pub(crate) fn on_token_rotated(&self) {
        self.lock().target = Failures::default();
    }
}

#[cfg(test)]
mod tests {
    use super::{AuthDecision::*, *};
    use std::{
        net::Ipv4Addr,
        sync::atomic::{AtomicUsize, Ordering},
    };

    fn ip(last: u8) -> IpAddr {
        IpAddr::V4(Ipv4Addr::new(192, 0, 2, last))
    }
    fn secs(s: u64) -> Duration {
        Duration::from_secs(s)
    }

    #[test]
    fn compare_all_bytes_and_lengths() {
        for a in [b"".as_slice(), b"123456", b"\0"] {
            assert!(constant_time_eq(a, a));
        }
        for b in [
            b"".as_slice(),
            b"023456",
            b"120456",
            b"123450",
            b"12345",
            b"123456\0",
        ] {
            assert!(!constant_time_eq(b"123456", b));
            assert!(!constant_time_eq(b, b"123456"));
        }
        assert!(!constant_time_eq(&[0; 256], &[]));
    }

    #[test]
    fn mapped_sources_share_sliding_admission_budget() {
        let l = PairingAuthLimiter::new(AuthLimitConfig {
            source_admission_limit: 2,
            ..Default::default()
        });
        let t = Instant::now();
        let mapped = IpAddr::V6(Ipv4Addr::new(192, 0, 2, 1).to_ipv6_mapped());
        assert_eq!(l.admit_connection(ip(1), t), Ok(()));
        assert_eq!(l.admit_connection(mapped, t + secs(40)), Ok(()));
        assert_eq!(l.admit_connection(mapped, t + secs(59)), Err(secs(1)));
        assert_eq!(l.admit_connection(ip(1), t + secs(60)), Ok(()));
        assert_eq!(l.admit_connection(ip(1), t + secs(60)), Err(secs(40)));
    }

    #[test]
    fn cooldown_never_compares_and_replies_are_bounded() {
        let l = PairingAuthLimiter::new(AuthLimitConfig {
            source_admission_limit: 1,
            ..Default::default()
        });
        let t = Instant::now();
        for _ in 0..5 {
            assert_eq!(l.verify_token(ip(1), t, || false), Rejected);
        }
        let calls = AtomicUsize::new(0);
        assert_eq!(
            l.verify_token(ip(1), t, || {
                calls.fetch_add(1, Ordering::Relaxed);
                true
            }),
            RateLimited {
                retry_after: secs(30)
            }
        );
        assert_eq!(calls.load(Ordering::Relaxed), 0);
        assert_eq!(l.admit_connection(ip(1), t), Err(secs(30)));
        assert_eq!(l.reserve_rejection(ip(1), t), Some(secs(30)));
        assert_eq!(l.reserve_rejection(ip(1), t), None);
    }

    #[test]
    fn exponential_cooldown_caps_and_recovers() {
        let l = PairingAuthLimiter::new(AuthLimitConfig {
            source_failure_limit: 1,
            ..Default::default()
        });
        let mut t = Instant::now();
        for delay in [30, 60, 120, 240, 480, 900, 900] {
            assert_eq!(l.verify_token(ip(1), t, || false), Rejected);
            t += secs(delay);
            assert_eq!(
                l.verify_token(ip(1), t - secs(1), || panic!()),
                RateLimited {
                    retry_after: secs(1)
                }
            );
        }
        assert_eq!(l.verify_token(ip(1), t, || true), Accepted);
    }

    #[test]
    fn success_resets_only_source_and_old_failures_expire() {
        let l = PairingAuthLimiter::new(AuthLimitConfig {
            source_failure_limit: 2,
            target_failure_limit: 3,
            ..Default::default()
        });
        let t = Instant::now();
        assert_eq!(l.verify_token(ip(1), t, || false), Rejected);
        assert_eq!(l.verify_token(ip(1), t + secs(900), || false), Rejected);
        let t = t + secs(900);
        assert_eq!(l.verify_token(ip(1), t, || true), Accepted);
        assert_eq!(l.verify_token(ip(1), t, || false), Rejected);
        assert_eq!(l.verify_token(ip(1), t, || true), Accepted);
        assert_eq!(l.verify_token(ip(2), t, || false), Rejected);
        assert_eq!(
            l.verify_token(ip(3), t, || panic!()),
            RateLimited {
                retry_after: secs(30)
            }
        );
    }

    #[test]
    fn rotation_clears_target_only_and_retry_uses_longest_bucket() {
        let l = PairingAuthLimiter::new(AuthLimitConfig {
            source_failure_limit: 2,
            target_failure_limit: 3,
            ..Default::default()
        });
        let t = Instant::now();
        for source in [1, 1, 2] {
            assert_eq!(l.verify_token(ip(source), t, || false), Rejected);
        }
        assert_eq!(
            l.verify_token(ip(3), t, || panic!()),
            RateLimited {
                retry_after: secs(30)
            }
        );
        l.on_token_rotated();
        assert_eq!(
            l.verify_token(ip(1), t, || panic!()),
            RateLimited {
                retry_after: secs(30)
            }
        );
        assert_eq!(l.verify_token(ip(3), t, || true), Accepted);
        let t = t + secs(30);
        for source in [1, 3, 4] {
            assert_eq!(l.verify_token(ip(source), t, || false), Rejected);
        }
        assert_eq!(
            l.verify_token(ip(1), t, || panic!()),
            RateLimited {
                retry_after: secs(60)
            }
        );
        assert_eq!(
            l.verify_token(ip(5), t, || panic!()),
            RateLimited {
                retry_after: secs(30)
            }
        );
    }

    #[test]
    fn bounded_map_prefers_expired_sources() {
        let l = PairingAuthLimiter::new(AuthLimitConfig {
            max_tracked_sources: 2,
            ..Default::default()
        });
        let t = Instant::now();
        l.verify_token(ip(1), t, || false);
        for i in 2..=200 {
            assert_eq!(
                l.admit_connection(ip(i), t + secs(u64::from(i) * 2)),
                Ok(())
            );
            assert!(l.lock().sources.len() <= 2);
        }
        assert!(l.lock().sources.contains_key(&ip(199)));
        l.verify_token(ip(1), t + secs(500), || false);
        assert_eq!(l.admit_connection(ip(2), t + secs(501)), Ok(()));
        assert_eq!(l.admit_connection(ip(3), t + secs(562)), Ok(()));
        assert!(l.lock().sources.contains_key(&ip(1)));
        assert!(!l.lock().sources.contains_key(&ip(2)));
    }
}

#[cfg(test)]
#[test]
fn ce_quiet_boundary() {
    let cfg = AuthLimitConfig::default();
    let mut f = Failures::default();
    let now = Instant::now();
    f.record(now, 2, &cfg);
    f.record(now, 2, &cfg);
    f.record(now + cfg.failure_window, 2, &cfg);
    assert_eq!(f.cooldown, Duration::ZERO);
}

#[cfg(test)]
#[test]
fn ce_cooldown_longer_than_window() {
    let cfg = AuthLimitConfig {
        failure_window: Duration::from_secs(45),
        base_cooldown: Duration::from_secs(30),
        max_cooldown: Duration::from_secs(60),
        ..Default::default()
    };
    let mut f = Failures::default();
    let mut now = Instant::now();
    f.record(now, 2, &cfg);
    for expected in [30, 60, 60] {
        f.record(now, 2, &cfg);
        assert_eq!(f.cooldown, Duration::from_secs(expected));
        now += f.cooldown;
    }
    f.record(now + Duration::from_nanos(1), 2, &cfg);
    assert_eq!(f.cooldown, Duration::ZERO);
}

#[cfg(test)]
#[test]
fn pbt_quiet_window() {
    crate::pbt::check(|c| {
        let cfg = AuthLimitConfig {
            failure_window: Duration::from_secs(60 + c.at(0) % 900),
            ..Default::default()
        };
        let mut f = Failures::default();
        let t = Instant::now();
        let limit = 2 + (c.at(1) % 12) as usize;
        for _ in 0..limit {
            f.record(t, limit, &cfg);
        }
        assert_eq!(f.cooldown, cfg.base_cooldown);
        f.record(t + cfg.failure_window, limit, &cfg);
        assert_eq!(f.recent.len(), 1);
        assert_eq!(f.cooldown, Duration::ZERO);
    });
}

#[cfg(test)]
#[test]
fn pbt_source_rotation() {
    crate::pbt::check(|c| {
        let v4 = std::net::Ipv4Addr::new(192, 0, 2, c.at(0) as u8);
        let mapped = IpAddr::V6(v4.to_ipv6_mapped());
        let other = IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);
        let t = Instant::now();
        let limit = 1 + (c.at(1) % 10) as usize;
        let limiter = PairingAuthLimiter::new(AuthLimitConfig {
            source_failure_limit: limit,
            target_failure_limit: limit,
            ..Default::default()
        });
        for i in 0..limit {
            assert_eq!(
                limiter.verify_token(if i % 2 == 0 { mapped } else { v4.into() }, t, || false),
                AuthDecision::Rejected
            );
        }
        assert!(matches!(
            limiter.verify_token(other, t, || true),
            AuthDecision::RateLimited { .. }
        ));
        limiter.on_token_rotated();
        assert_eq!(
            limiter.verify_token(other, t, || true),
            AuthDecision::Accepted
        );
        assert!(matches!(
            limiter.verify_token(v4.into(), t, || true),
            AuthDecision::RateLimited { .. }
        ));
    });
}
