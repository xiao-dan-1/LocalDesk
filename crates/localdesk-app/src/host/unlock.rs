//! Unlock coordination, credential cleanup and lock state reporting.

#[cfg(target_os = "linux")]
use localdesk_capture_linux::{can_unlock_via_gdm, is_gnome_screen_locked, unlock_via_gdm};
use localdesk_core::CaptureAvailabilityState;
use localdesk_proto::{unix_now_us, ControlMsg};
use localdesk_transport::HostSession;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::{info, warn};

pub(crate) struct PasswordScrub<'a>(pub(crate) &'a mut str);

fn scrub_utf8_bytes(secret: &mut str) {
    // SAFETY: the exclusive slice stays valid throughout the writes. All zero
    // bytes are valid UTF-8, and volatile stores survive dead-store elimination.
    unsafe {
        for byte in secret.as_bytes_mut() {
            std::ptr::write_volatile(byte, 0);
        }
    }
    std::sync::atomic::compiler_fence(Ordering::SeqCst);
}

impl Drop for PasswordScrub<'_> {
    fn drop(&mut self) {
        scrub_utf8_bytes(self.0);
    }
}

pub(super) enum UnlockPrecheck {
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    NotLocked,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    Unavailable,
    #[cfg_attr(target_os = "linux", allow(dead_code))]
    Unsupported,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    Failed(String),
}

type UnlockAttemptFuture<'a> =
    std::pin::Pin<Box<dyn std::future::Future<Output = std::result::Result<(), UnlockPrecheck>> + Send + 'a>>;

/// Serializes out-of-band Host unlock requests, enforces failure cooldowns, and
/// scrubs credential bytes immediately after verification completes.
pub(super) struct UnlockCoordinator {
    last_failure: tokio::sync::Mutex<Option<Instant>>,
}

impl UnlockCoordinator {
    pub(super) fn new() -> Self {
        Self {
            last_failure: tokio::sync::Mutex::new(None),
        }
    }

    pub(super) async fn unlock(&self, password: String) -> ControlMsg {
        self.unlock_with(password, |secret| {
            Box::pin(async move {
                #[cfg(target_os = "linux")]
                {
                    if !is_gnome_screen_locked().await {
                        return Err(UnlockPrecheck::NotLocked);
                    }
                    if !can_unlock_via_gdm().await {
                        return Err(UnlockPrecheck::Unavailable);
                    }
                    unlock_via_gdm(secret)
                        .await
                        .map_err(|err| UnlockPrecheck::Failed(err.to_string()))
                }
                #[cfg(not(target_os = "linux"))]
                {
                    let _ = secret;
                    Err(UnlockPrecheck::Unsupported)
                }
            })
        })
        .await
    }

    pub(super) async fn unlock_with<F>(&self, mut password: String, attempt: F) -> ControlMsg
    where
        F: for<'a> FnOnce(&'a str) -> UnlockAttemptFuture<'a>,
    {
        let pw = super::PasswordScrub(&mut password);
        if pw.0.is_empty() {
            return ControlMsg::UnlockResult {
                ok: false,
                message: "password must not be empty".to_string(),
            };
        }

        let mut last_fail_guard = self.last_failure.lock().await;
        if let Some(last_fail) = *last_fail_guard {
            if last_fail.elapsed() < Duration::from_secs(1) {
                return ControlMsg::UnlockResult {
                    ok: false,
                    message: "unlock rate limited; wait 1s and retry".to_string(),
                };
            }
        }

        match attempt(pw.0).await {
            Ok(()) => {
                *last_fail_guard = None;
                info!(target: super::LOG_TARGET, "remote host screen unlocked via GDM reauthentication");
                ControlMsg::UnlockResult {
                    ok: true,
                    message: "screen unlocked; restoring desktop session".to_string(),
                }
            }
            Err(UnlockPrecheck::NotLocked) => ControlMsg::UnlockResult {
                ok: false,
                message: "host screen is not locked".to_string(),
            },
            Err(UnlockPrecheck::Unavailable) => ControlMsg::UnlockResult {
                ok: false,
                message: "GDM reauthentication interface is unavailable on this host".to_string(),
            },
            Err(UnlockPrecheck::Unsupported) => ControlMsg::UnlockResult {
                ok: false,
                message: "remote unlock is only supported on Linux GNOME hosts".to_string(),
            },
            Err(UnlockPrecheck::Failed(err)) => {
                *last_fail_guard = Some(Instant::now());
                warn!(target: super::LOG_TARGET, error = %err, "remote GDM unlock failed");
                ControlMsg::UnlockResult {
                    ok: false,
                    message: format!("unlock failed: {err}"),
                }
            }
        }
    }
}

pub(super) async fn compute_can_unlock() -> bool {
    #[cfg(target_os = "linux")]
    {
        can_unlock_via_gdm().await
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

pub(super) async fn handle_unlock_session(mut session: HostSession, unlock_coord: Arc<UnlockCoordinator>) {
    let _ = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            match session.control_rx.recv_control().await {
                Ok(ControlMsg::UnlockRequest { password }) => {
                    let reply = unlock_coord.unlock(password).await;
                    let _ = session.control_tx.send_control(&reply).await;
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    session.close("unlock complete");
                    break;
                }
                Ok(ControlMsg::Ping { client_us }) => {
                    let _ = session
                        .control_tx
                        .send_control(&ControlMsg::Pong {
                            client_us,
                            host_us: unix_now_us(),
                        })
                        .await;
                }
                Ok(_) => {}
                Err(_) => break,
            }
        }
    })
    .await;
}

pub(super) fn compute_host_status(state: CaptureAvailabilityState, can_unlock_gdm: bool) -> (bool, bool) {
    let locked = state != CaptureAvailabilityState::Ready;
    let can_unlock = state == CaptureAvailabilityState::Locked && can_unlock_gdm;
    (locked, can_unlock)
}
