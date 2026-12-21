//! GDM password conversation and unlock confirmation, independent of the D-Bus transport.

use anyhow::{bail, Result};
use std::time::Duration;

pub(super) const GDM_PASSWORD_SERVICE: &str = "gdm-password";
pub(super) const GDM_REAUTH_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum GdmSignal<'a> {
    SecretInfoQuery(&'a str),
    VerificationComplete(&'a str),
    VerificationFailed(&'a str),
    Problem(&'a str, &'a str),
    ServiceUnavailable(&'a str, &'a str),
    ConversationStopped(&'a str),
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum GdmStep {
    WaitMore,
    AnswerPassword,
    Complete,
    Fail(String),
    CancelAndFail(String),
}

#[derive(Debug, Default)]
pub(super) struct GdmVerifierState {
    answered: bool,
    last_problem: Option<String>,
}

impl GdmVerifierState {
    pub(super) fn new() -> Self {
        Self::default()
    }

    pub(super) fn handle_signal(&mut self, sig: GdmSignal<'_>) -> GdmStep {
        match sig {
            GdmSignal::SecretInfoQuery(svc) if svc == GDM_PASSWORD_SERVICE => {
                if !self.answered {
                    self.answered = true;
                    GdmStep::AnswerPassword
                } else {
                    let msg = self
                        .last_problem
                        .clone()
                        .unwrap_or_else(|| "authentication failed (invalid password)".to_string());
                    GdmStep::CancelAndFail(msg)
                }
            }
            GdmSignal::Problem(svc, msg) if svc == GDM_PASSWORD_SERVICE => {
                let cleaned = msg.trim();
                if !cleaned.is_empty() {
                    self.last_problem = Some(cleaned.to_string());
                }
                GdmStep::WaitMore
            }
            GdmSignal::VerificationComplete(svc) if svc == GDM_PASSWORD_SERVICE => GdmStep::Complete,
            GdmSignal::VerificationFailed(svc) if svc == GDM_PASSWORD_SERVICE => {
                let msg = self
                    .last_problem
                    .clone()
                    .unwrap_or_else(|| "authentication failed (invalid password)".to_string());
                GdmStep::Fail(msg)
            }
            GdmSignal::ServiceUnavailable(svc, msg) if svc == GDM_PASSWORD_SERVICE => {
                let cleaned = msg.trim();
                let err = if cleaned.is_empty() {
                    "GDM password verification service is unavailable".to_string()
                } else {
                    cleaned.to_string()
                };
                GdmStep::Fail(err)
            }
            GdmSignal::ConversationStopped(svc) if svc == GDM_PASSWORD_SERVICE => {
                let msg = self
                    .last_problem
                    .clone()
                    .unwrap_or_else(|| "GDM verification conversation stopped".to_string());
                GdmStep::Fail(msg)
            }
            _ => GdmStep::WaitMore,
        }
    }
}

pub(super) async fn confirm_screen_unlocked_with<F, Fut>(
    max_polls: usize,
    poll_interval: Duration,
    mut query_locked: F,
) -> Result<()>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<bool>>,
{
    for _ in 0..max_polls {
        if matches!(query_locked().await, Ok(false)) {
            return Ok(());
        }
        tokio::time::sleep(poll_interval).await;
    }
    bail!(
        "GDM reauthentication completed, but GNOME screen remained locked (host may be in a non-graphical logind session)"
    );
}
