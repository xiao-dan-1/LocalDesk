use std::future::Future;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use futures_util::StreamExt;
use zbus::{connection::Builder, Connection, Message, MessageStream};

use super::{
    confirm_screen_unlocked_with, GdmSignal, GdmStep, GdmVerifierState, GDM_PASSWORD_SERVICE,
    GDM_REAUTH_TIMEOUT,
};

const SESSION: &str = "/org/gnome/DisplayManager/Session";
const VERIFIER: &str = "org.gnome.DisplayManager.UserVerifier";

pub(super) struct SubscribedGdmVerifier(MessageStream);

pub(super) struct ActiveGdmVerifier {
    connection: Connection,
    messages: MessageStream,
}

impl SubscribedGdmVerifier {
    pub(super) async fn subscribe(channel: Builder<'_>) -> Result<Self> {
        let connection = channel
            .p2p()
            .build()
            .await
            .context("connect to GDM P2P reauthentication channel")?;
        Ok(Self(MessageStream::from(connection)))
    }

    pub(super) async fn begin_verification(self, username: &str) -> Result<ActiveGdmVerifier> {
        let connection = Connection::from(&self.0);
        connection
            .call_method(
                None::<&str>,
                SESSION,
                Some(VERIFIER),
                "BeginVerificationForUser",
                &(GDM_PASSWORD_SERVICE, username),
            )
            .await
            .context("call GDM UserVerifier.BeginVerificationForUser")?;
        Ok(ActiveGdmVerifier {
            connection,
            messages: self.0,
        })
    }
}

impl ActiveGdmVerifier {
    pub(super) async fn unlock<Fut>(
        mut self,
        password: &str,
        query_locked: impl FnMut() -> Fut,
    ) -> Result<()>
    where
        Fut: Future<Output = Result<bool>>,
    {
        let outcome = tokio::time::timeout(GDM_REAUTH_TIMEOUT, async {
            let mut state = GdmVerifierState::new();
            while let Some(item) = self.messages.next().await {
                let msg = item.context("read GDM P2P D-Bus message")?;
                match handle_message(&mut state, &msg)? {
                    GdmStep::WaitMore => {}
                    GdmStep::AnswerPassword => {
                        self.connection
                            .call_method(
                                None::<&str>,
                                SESSION,
                                Some(VERIFIER),
                                "AnswerQuery",
                                &(GDM_PASSWORD_SERVICE, password),
                            )
                            .await
                            .context("call GDM UserVerifier.AnswerQuery")?;
                    }
                    GdmStep::Complete => {
                        return confirm_screen_unlocked_with(
                            50,
                            Duration::from_millis(100),
                            query_locked,
                        )
                        .await;
                    }
                    GdmStep::Fail(reason) => bail!("{reason}"),
                    GdmStep::CancelAndFail(reason) => {
                        let _ = self.cancel().await;
                        bail!("{reason}");
                    }
                }
            }
            bail!("GDM reauthentication stream closed unexpectedly")
        })
        .await;

        match outcome {
            Ok(res) => res,
            Err(_) => {
                let _ = tokio::time::timeout(Duration::from_millis(500), self.cancel()).await;
                bail!("GDM reauthentication timed out after 15s")
            }
        }
    }

    async fn cancel(&self) -> Result<()> {
        self.connection
            .call_method(None::<&str>, SESSION, Some(VERIFIER), "Cancel", &())
            .await?;
        Ok(())
    }
}

fn handle_message(state: &mut GdmVerifierState, msg: &Message) -> Result<GdmStep> {
    let header = msg.header();
    if header.message_type() != zbus::message::Type::Signal
        || header.interface().map(|i| i.as_str()) != Some(VERIFIER)
    {
        return Ok(GdmStep::WaitMore);
    }
    let member = header.member().map(|m| m.as_str());
    Ok(match member {
        Some("SecretInfoQuery") => {
            let (svc, _query): (String, String) = msg
                .body()
                .deserialize()
                .context("decode SecretInfoQuery")?;
            state.handle_signal(GdmSignal::SecretInfoQuery(&svc))
        }
        Some("VerificationComplete") => {
            let (svc,): (String,) = msg
                .body()
                .deserialize()
                .context("decode VerificationComplete")?;
            state.handle_signal(GdmSignal::VerificationComplete(&svc))
        }
        Some("VerificationFailed") => {
            let (svc,): (String,) = msg
                .body()
                .deserialize()
                .context("decode VerificationFailed")?;
            state.handle_signal(GdmSignal::VerificationFailed(&svc))
        }
        Some("Problem") => {
            let (svc, text): (String, String) =
                msg.body().deserialize().context("decode Problem")?;
            state.handle_signal(GdmSignal::Problem(&svc, &text))
        }
        Some("ServiceUnavailable") => {
            let (svc, text): (String, String) = msg
                .body()
                .deserialize()
                .context("decode ServiceUnavailable")?;
            state.handle_signal(GdmSignal::ServiceUnavailable(&svc, &text))
        }
        Some("ConversationStopped") => {
            let (svc,): (String,) = msg
                .body()
                .deserialize()
                .context("decode ConversationStopped")?;
            state.handle_signal(GdmSignal::ConversationStopped(&svc))
        }
        _ => state.handle_signal(GdmSignal::Other),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use zbus::{connection::socket::Channel, Guid};

    const BEGIN: &str = "BeginVerificationForUser";
    const USER: &str = "test-user";

    struct Peer {
        connection: Connection,
        calls: MessageStream,
    }

    impl Peer {
        async fn pair() -> Result<(Builder<'static>, Self)> {
            let (client, server) = Channel::pair();
            let guid = Guid::generate();
            let connection = Builder::authenticated_socket(server, guid.clone())?
                .p2p()
                .build()
                .await?;
            let calls = MessageStream::from(&connection);
            Ok((
                Builder::authenticated_socket(client, guid)?,
                Self { connection, calls },
            ))
        }

        async fn reply(&mut self, method: &str, value: &str, signals: &[Message]) -> Result<()> {
            let call = self.calls.next().await.context("missing verifier call")??;
            let header = call.header();
            assert_eq!(header.path().unwrap().as_str(), SESSION);
            assert_eq!(header.interface().unwrap().as_str(), VERIFIER);
            assert_eq!(header.member().unwrap().as_str(), method);
            let (service, arg): (String, String) = call.body().deserialize()?;
            assert_eq!(service, GDM_PASSWORD_SERVICE);
            assert_eq!(arg, value);
            for signal in signals {
                self.connection.send(signal).await?;
            }
            self.connection.reply(&header, &()).await?;
            Ok(())
        }
    }

    fn signal(name: &str, text: Option<&str>) -> Result<Message> {
        let builder = Message::signal(SESSION, VERIFIER, name)?;
        Ok(match text {
            Some(text) => builder.build(&(GDM_PASSWORD_SERVICE, text))?,
            None => builder.build(&(GDM_PASSWORD_SERVICE,))?,
        })
    }

    async fn begin(signals: &[Message]) -> Result<(ActiveGdmVerifier, Peer)> {
        let (channel, mut peer) = Peer::pair().await?;
        let subscribed = SubscribedGdmVerifier::subscribe(channel).await?;
        let (active, ()) = tokio::try_join!(
            subscribed.begin_verification(USER),
            peer.reply(BEGIN, USER, signals),
        )?;
        Ok((active, peer))
    }

    #[tokio::test]
    async fn immediate_secret_query_and_completion_unlock() -> Result<()> {
        let (active, mut peer) = begin(&[signal("SecretInfoQuery", Some("Password:"))?]).await?;
        let complete = [signal("VerificationComplete", None)?];
        let mut confirmed = false;
        tokio::try_join!(
            active.unlock("test-password", || {
                confirmed = true;
                std::future::ready(Ok(false))
            }),
            peer.reply("AnswerQuery", "test-password", &complete),
        )?;
        assert!(confirmed);
        Ok(())
    }

    async fn failure_reason(signals: &[Message]) -> Result<String> {
        let (active, _peer) = begin(signals).await?;
        let err = active
            .unlock("unused", || async { panic!("unexpected unlock confirmation") })
            .await
            .unwrap_err();
        Ok(err.to_string())
    }

    #[tokio::test]
    async fn immediate_verification_failed_rejects() -> Result<()> {
        let reason = failure_reason(&[signal("VerificationFailed", None)?]).await?;
        assert_eq!(reason, "authentication failed (invalid password)");
        Ok(())
    }

    #[tokio::test]
    async fn immediate_problem_preserves_failure_reason() -> Result<()> {
        let reason = failure_reason(&[
            signal("Problem", Some("  account locked  "))?,
            signal("VerificationFailed", None)?,
        ])
        .await?;
        assert_eq!(reason, "account locked");
        Ok(())
    }

    #[tokio::test]
    async fn late_subscription_loses_immediate_signals() -> Result<()> {
        // A later signal on the same FIFO bounds the observation without a timer.
        async fn count_before_marker(peer: &Peer, messages: &mut MessageStream) -> Result<usize> {
            peer.connection
                .send(&signal("VerificationComplete", None)?)
                .await?;
            let mut count = 0;
            loop {
                let msg = messages.next().await.context("missing marker")??;
                if msg.message_type() != zbus::message::Type::Signal {
                    continue;
                }
                match msg.header().member().unwrap().as_str() {
                    "VerificationFailed" => count += 1,
                    "VerificationComplete" => return Ok(count),
                    other => panic!("unexpected signal {other}"),
                }
            }
        }

        let signals = (0..8)
            .map(|_| signal("VerificationFailed", None))
            .collect::<Result<Vec<_>>>()?;
        let (channel, mut peer) = Peer::pair().await?;
        let client = channel.p2p().build().await?;
        let args = (GDM_PASSWORD_SERVICE, USER);
        let (reply, sent) = tokio::join!(
            client.call_method(None::<&str>, SESSION, Some(VERIFIER), BEGIN, &args),
            peer.reply(BEGIN, USER, &signals),
        );
        reply?;
        sent?;
        let mut late = MessageStream::from(client);
        let late_count = count_before_marker(&peer, &mut late).await?;

        let (mut active, peer) = begin(&signals).await?;
        let early_count = count_before_marker(&peer, &mut active.messages).await?;
        let total = signals.len();
        println!("Late subscription received {late_count}/{total}, typestate {early_count}/{total}");
        assert_eq!((late_count, early_count), (0, total));
        Ok(())
    }
}
