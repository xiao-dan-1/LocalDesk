//! Sleep and lock handling, standby transitions and Wayland session recovery.

use super::portal::connect_portal_bundle;
use super::runtime::{build_uncached_proxy, WaylandRuntime};
use super::tokens::{
    classify_portal_start_error, load_restore_token, read_token_fingerprint,
    required_token_filename, token_path_for, PortalStartFailureKind, TokenFileFingerprint,
};
use super::unlock::is_gnome_screen_locked;
use anyhow::Result;
use futures_util::StreamExt;
use localdesk_core::CaptureAvailabilityState;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tracing::{debug, info, warn};

const CONSENT_REQUIRED_RETRY_WAIT: Duration = Duration::from_secs(30);
const MISSING_TOKEN_WAIT: Duration = Duration::from_secs(5);

pub(super) fn recovery_backoff_secs(attempt: u32) -> u64 {
    (1u64 << attempt.min(4)).min(15)
}

async fn sleep_interruptible(duration: Duration, shutdown: &AtomicBool) {
    let deadline = tokio::time::Instant::now() + duration;
    while tokio::time::Instant::now() < deadline && !shutdown.load(Ordering::Acquire) {
        let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
        tokio::time::sleep(rem.min(Duration::from_millis(200))).await;
    }
}

pub(super) fn apply_prepare_for_sleep(runtime: &WaylandRuntime, going_to_sleep: bool) {
    if runtime.shutdown.load(Ordering::Acquire) {
        return;
    }
    if going_to_sleep {
        runtime.sleeping.store(true, Ordering::Release);
        runtime.set_availability_state(CaptureAvailabilityState::PortalNotReady);
        runtime.invalidate_current("systemd-logind PrepareForSleep(true)");
    } else {
        runtime.sleeping.store(false, Ordering::Release);
        if runtime.available.load(Ordering::Acquire) {
            runtime.invalidate_current("systemd-logind PrepareForSleep(false) resume rebuild");
        } else {
            runtime.recovery_notify.notify_one();
        }
    }
}

pub(super) fn spawn_logind_sleep_watcher(runtime: Arc<WaylandRuntime>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let Ok(conn) = zbus::Connection::system().await else {
            debug!(target: crate::LOG_TARGET, "system D-Bus unavailable; skipping systemd-logind PrepareForSleep watcher");
            return;
        };
        let Ok(proxy) = build_uncached_proxy(
            &conn,
            "org.freedesktop.login1",
            "/org/freedesktop/login1",
            "org.freedesktop.login1.Manager",
        )
        .await
        else {
            debug!(target: crate::LOG_TARGET, "org.freedesktop.login1 unavailable; skipping PrepareForSleep watcher");
            return;
        };
        let Ok(mut stream) = proxy.receive_signal("PrepareForSleep").await else {
            debug!(target: crate::LOG_TARGET, "failed to subscribe PrepareForSleep signal");
            return;
        };
        debug!(target: crate::LOG_TARGET, "subscribed to systemd-logind PrepareForSleep signal");

        while !runtime.shutdown.load(Ordering::Acquire) {
            let Some(msg) = stream.next().await else {
                break;
            };
            let Ok(going_to_sleep) = msg.body().deserialize::<bool>() else {
                continue;
            };
            if going_to_sleep {
                info!(target: crate::LOG_TARGET, "system entering sleep (PrepareForSleep=true); suspending Wayland capture");
                apply_prepare_for_sleep(&runtime, true);
            } else {
                info!(target: crate::LOG_TARGET, "system resumed from sleep (PrepareForSleep=false); settling before Wayland rebuild");
                sleep_interruptible(Duration::from_millis(600), &runtime.shutdown).await;
                apply_prepare_for_sleep(&runtime, false);
            }
        }
    })
}

async fn wait_until_screen_unlocked(shutdown: &AtomicBool) -> Result<()> {
    if shutdown.load(Ordering::Acquire) {
        return Ok(());
    }
    let Ok(conn) = zbus::Connection::session().await else {
        return Ok(());
    };
    let Ok(proxy) = build_uncached_proxy(
        &conn,
        "org.gnome.ScreenSaver",
        "/org/gnome/ScreenSaver",
        "org.gnome.ScreenSaver",
    )
    .await
    else {
        return Ok(());
    };

    let mut is_locked: bool = proxy.call("GetActive", &()).await.unwrap_or(false);
    if !is_locked {
        return Ok(());
    }

    info!(target: crate::LOG_TARGET, "GNOME screen is locked; waiting for unlock signal before rebuilding Wayland session");
    let mut signals = proxy.receive_signal("ActiveChanged").await.ok();
    let mut poll_tick = tokio::time::interval(Duration::from_secs(5));
    poll_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    poll_tick.tick().await;
    let mut shutdown_tick = tokio::time::interval(Duration::from_millis(200));
    shutdown_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    while is_locked && !shutdown.load(Ordering::Acquire) {
        tokio::select! {
            maybe_msg = async {
                match signals.as_mut() {
                    Some(s) => s.next().await,
                    None => std::future::pending().await,
                }
            } => {
                if let Some(msg) = maybe_msg {
                    if let Ok(active) = msg.body().deserialize::<bool>() {
                        is_locked = active;
                    }
                } else {
                    signals = None;
                }
            }
            _ = poll_tick.tick() => {
                if let Ok(active) = proxy.call::<_, _, bool>("GetActive", &()).await {
                    is_locked = active;
                }
            }
            _ = shutdown_tick.tick() => {}
        }
    }

    if !shutdown.load(Ordering::Acquire) {
        info!(target: crate::LOG_TARGET, "GNOME screen unlocked; settling before Wayland session rebuild");
        tokio::time::sleep(Duration::from_millis(400)).await;
    }
    Ok(())
}

async fn wait_for_token_change_or_timeout(
    token_path: Option<&Path>,
    prev_fp: Option<TokenFileFingerprint>,
    timeout: Duration,
    shutdown: &AtomicBool,
) {
    let deadline = tokio::time::Instant::now() + timeout;
    while tokio::time::Instant::now() < deadline && !shutdown.load(Ordering::Acquire) {
        if let Some(path) = token_path {
            let cur_fp = read_token_fingerprint(path);
            if cur_fp.is_some() && cur_fp != prev_fp {
                info!(target: crate::LOG_TARGET, path = %path.display(), "detected updated Wayland restore_token; retrying recovery");
                return;
            }
        }
        let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
        tokio::time::sleep(rem.min(Duration::from_millis(500))).await;
    }
}

pub(super) async fn run_recovery_loop(runtime: Arc<WaylandRuntime>) {
    let mut logged_missing_token = false;
    while !runtime.shutdown.load(Ordering::Acquire) {
        runtime.recovery_notify.notified().await;
        // Give GNOME ScreenSaver / Mutter a short settle window after Session::Closed
        // so GetActive reflects lock state before probing create_session().
        sleep_interruptible(Duration::from_millis(300), &runtime.shutdown).await;
        let mut attempt = 0u32;

        while !runtime.available.load(Ordering::Acquire)
            && !runtime.shutdown.load(Ordering::Acquire)
        {
            let old_thread = runtime
                .active_pw
                .lock()
                .ok()
                .and_then(|mut g| g.as_mut().and_then(|pw| pw.take_thread()));
            if let Some(handle) = old_thread {
                let _ = tokio::task::spawn_blocking(move || {
                    let _ = handle.join();
                })
                .await;
            }

            while runtime.sleeping.load(Ordering::Acquire)
                && !runtime.shutdown.load(Ordering::Acquire)
            {
                runtime.set_availability_state(CaptureAvailabilityState::PortalNotReady);
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            if runtime.shutdown.load(Ordering::Acquire) {
                break;
            }

            if is_gnome_screen_locked().await {
                runtime.set_availability_state(CaptureAvailabilityState::Locked);
                let _ = wait_until_screen_unlocked(&runtime.shutdown).await;
                if runtime.shutdown.load(Ordering::Acquire) {
                    break;
                }
            }

            let token_path = token_path_for(required_token_filename(runtime.enable_input));
            if runtime.unattended {
                let has_token = token_path
                    .as_deref()
                    .and_then(load_restore_token)
                    .is_some();
                if !has_token {
                    runtime.set_availability_state(CaptureAvailabilityState::ConsentRequired);
                    if !logged_missing_token {
                        logged_missing_token = true;
                        warn!(target: crate::LOG_TARGET,
                            token_path = %token_path.as_ref().map(|p| p.display().to_string()).unwrap_or_else(|| "<unknown>".to_string()),
                            "unattended Wayland capture waiting for initial restore_token; run `localdesk host` interactively once in the desktop session to grant Portal consent"
                        );
                    }
                    wait_for_token_change_or_timeout(
                        token_path.as_deref(),
                        None,
                        MISSING_TOKEN_WAIT,
                        &runtime.shutdown,
                    )
                    .await;
                    continue;
                }
            }
            logged_missing_token = false;

            runtime.set_availability_state(CaptureAvailabilityState::PortalNotReady);
            let next_gen = runtime.generation.fetch_add(1, Ordering::AcqRel) + 1;
            match connect_portal_bundle(runtime.enable_input, next_gen, &runtime, false).await {
                Ok(bundle) => {
                    let node_id = bundle
                        .streams
                        .get(bundle.active_index)
                        .map(|s| s.node_id)
                        .unwrap_or(0);
                    let width = bundle.width;
                    let height = bundle.height;
                    runtime.install_bundle(next_gen, bundle);
                    info!(target: crate::LOG_TARGET,
                        generation = next_gen,
                        node_id,
                        width,
                        height,
                        "Wayland session self-healed; capture/input/clipboard restored"
                    );
                    break;
                }
                Err(err) => {
                    let locked_now = is_gnome_screen_locked().await;
                    let kind = classify_portal_start_error(&err, locked_now);
                    let err_chain = format!("{err:#}");
                    match kind {
                        PortalStartFailureKind::Locked => {
                            runtime.set_availability_state(CaptureAvailabilityState::Locked);
                            warn!(target: crate::LOG_TARGET,
                                generation = next_gen,
                                error = %err_chain,
                                "Wayland session recovery paused while screen is locked"
                            );
                        }
                        PortalStartFailureKind::ConsentRequired if runtime.unattended => {
                            runtime.set_availability_state(CaptureAvailabilityState::ConsentRequired);
                            let fp = token_path.as_deref().and_then(read_token_fingerprint);
                            warn!(target: crate::LOG_TARGET,
                                generation = next_gen,
                                error = %err_chain,
                                retry_secs = CONSENT_REQUIRED_RETRY_WAIT.as_secs(),
                                "Wayland restore_token requires fresh interactive portal consent; holding unattended standby without clearing token"
                            );
                            wait_for_token_change_or_timeout(
                                token_path.as_deref(),
                                fp,
                                CONSENT_REQUIRED_RETRY_WAIT,
                                &runtime.shutdown,
                            )
                            .await;
                        }
                        PortalStartFailureKind::Transient | PortalStartFailureKind::ConsentRequired => {
                            runtime.set_availability_state(CaptureAvailabilityState::PortalNotReady);
                            let backoff_secs = recovery_backoff_secs(attempt);
                            attempt = attempt.saturating_add(1);
                            warn!(target: crate::LOG_TARGET,
                                generation = next_gen,
                                error = %err_chain,
                                backoff_secs,
                                "Wayland session recovery failed; backing off"
                            );
                            sleep_interruptible(Duration::from_secs(backoff_secs), &runtime.shutdown)
                                .await;
                        }
                    }
                }
            }
        }
    }
}

pub(super) fn enter_standby(runtime: &WaylandRuntime, state: CaptureAvailabilityState, reason: &str) {
    if runtime.width.load(Ordering::Acquire) == 0 {
        runtime.width.store(1920, Ordering::Release);
    }
    if runtime.height.load(Ordering::Acquire) == 0 {
        runtime.height.store(1080, Ordering::Release);
    }
    runtime.available.store(false, Ordering::Release);
    runtime.set_availability_state(state);
    warn!(target: crate::LOG_TARGET, state = state.as_str(), reason, "starting Wayland Host in standby mode");
    runtime.recovery_notify.notify_one();
}

pub(super) async fn handle_startup_portal_error(
    runtime: &WaylandRuntime,
    unattended: bool,
    err: anyhow::Error,
) -> Result<()> {
    let screen_locked = is_gnome_screen_locked().await;
    let kind = classify_portal_start_error(&err, screen_locked);
    let err_chain = format!("{err:#}");
    match kind {
        PortalStartFailureKind::Locked => {
            enter_standby(
                runtime,
                CaptureAvailabilityState::Locked,
                &format!("GNOME screen is locked at startup ({err_chain})"),
            );
            Ok(())
        }
        PortalStartFailureKind::Transient if unattended => {
            enter_standby(
                runtime,
                CaptureAvailabilityState::PortalNotReady,
                &format!("Wayland portal/PipeWire not ready in unattended mode ({err_chain})"),
            );
            Ok(())
        }
        PortalStartFailureKind::ConsentRequired if unattended => {
            enter_standby(
                runtime,
                CaptureAvailabilityState::ConsentRequired,
                &format!(
                    "Wayland restore_token missing or requires interactive consent; run `localdesk host` interactively once in the desktop session ({err_chain})"
                ),
            );
            Ok(())
        }
        _ => Err(err),
    }
}
