use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use localdesk_transport::{BulkMessage, BulkReceiveError, BulkReceiver, BulkSender};
use tokio::sync::Notify;
use tracing::{info, warn};

#[derive(Default)]
pub(crate) struct OutgoingPng {
    latest: Mutex<Option<Vec<u8>>>,
    ready: Notify,
}

impl OutgoingPng {
    pub(crate) fn enqueue(&self, png: Vec<u8>) {
        if let Ok(mut slot) = self.latest.lock() {
            *slot = Some(png);
        }
        self.ready.notify_one();
    }

    pub(crate) fn take(&self) -> Option<Vec<u8>> {
        self.latest.lock().ok()?.take()
    }

    async fn send_until_stopped<F>(
        &self,
        stop: &AtomicBool,
        direction: &'static str,
        mut send: impl FnMut(BulkMessage) -> F,
    ) where
        F: std::future::Future<Output = anyhow::Result<()>>,
    {
        while !stop.load(Ordering::Acquire) {
            if let Some(png) = self.take() {
                let bytes = png.len();
                match send(BulkMessage::ClipboardImagePng(png)).await {
                    Ok(()) => info!(bytes, direction, "sent clipboard image sync"),
                    Err(err) => {
                        warn!(bytes, direction, error = %err, "bulk clipboard image send failed");
                    }
                }
                continue;
            }
            tokio::select! {
                _ = self.ready.notified() => {}
                _ = tokio::time::sleep(Duration::from_millis(250)) => {}
            }
        }
    }

    pub(crate) async fn send_images(
        self: Arc<Self>,
        sender: BulkSender,
        stop: Arc<AtomicBool>,
        direction: &'static str,
    ) {
        let sender = &sender;
        self.send_until_stopped(&stop, direction, |msg| async move { sender.send_bulk(&msg).await })
            .await;
    }
}

pub(crate) async fn next_image(
    receiver: &BulkReceiver,
    stop: &AtomicBool,
    side: &'static str,
) -> Option<Vec<u8>> {
    while !stop.load(Ordering::Acquire) {
        let result = receiver.recv_bulk().await;
        if stop.load(Ordering::Acquire) {
            break;
        }
        match result {
            Ok(BulkMessage::ClipboardImagePng(png)) => return Some(png),
            Err(BulkReceiveError::Closed) => break,
            Err(BulkReceiveError::Connection(err)) => {
                warn!(side, error = %err, "bulk connection failed");
                break;
            }
            Err(BulkReceiveError::Stream(err)) => {
                warn!(side, error = %err, "ignored invalid bulk stream");
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn outgoing_png_only_sends_latest_pending_image() {
        let slot = OutgoingPng::default();
        let stop = AtomicBool::new(false);
        slot.enqueue(vec![1]);
        slot.enqueue(vec![2]);
        let mut sent = Vec::new();
        slot.send_until_stopped(&stop, "test", |msg| {
            let BulkMessage::ClipboardImagePng(png) = msg;
            sent.push(png);
            stop.store(true, Ordering::Release);
            std::future::ready(Ok(()))
        })
        .await;
        assert_eq!(sent, [vec![2]]);
    }

    #[tokio::test]
    async fn outgoing_png_stops_before_sending_on_wakeup() {
        let slot = OutgoingPng::default();
        let stop = AtomicBool::new(false);
        let worker = slot.send_until_stopped(&stop, "test", |_| async {
            panic!("sent an image after stop")
        });
        tokio::pin!(worker);
        tokio::select! {
            biased;
            _ = &mut worker => panic!("exited before stop"),
            _ = std::future::ready(()) => {}
        }
        stop.store(true, Ordering::Release);
        slot.enqueue(vec![3]);
        worker.await;
        assert_eq!(slot.take(), Some(vec![3]));
    }
}
