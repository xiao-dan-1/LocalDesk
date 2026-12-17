use std::sync::atomic::{AtomicBool, Ordering};

use localdesk_transport::{BulkMessage, BulkReceiveError, BulkReceiver};
use tracing::warn;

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
