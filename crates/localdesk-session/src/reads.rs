use std::collections::HashMap;
use std::future::Future;

use anyhow::Result;
use tokio::sync::oneshot;
use tokio::task::{Id, JoinError, JoinSet};

struct Read {
    stream_id: u64,
    index: u64,
    cancel: Option<oneshot::Sender<()>>,
}

pub(super) struct InFlightVideoReads<T> {
    tasks: JoinSet<Result<T>>,
    reads: HashMap<Id, Read>,
}

impl<T: Send + 'static> InFlightVideoReads<T> {
    pub(super) fn new() -> Self {
        Self {
            tasks: JoinSet::new(),
            reads: HashMap::with_capacity(super::reorder::MAX_CONCURRENT_VIDEO_RECV),
        }
    }

    pub(super) fn len(&self) -> usize {
        self.tasks.len()
    }

    pub(super) fn is_empty(&self) -> bool {
        self.tasks.is_empty()
    }

    pub(super) fn spawn<F>(
        &mut self,
        stream_id: u64,
        index: u64,
        read: impl FnOnce(oneshot::Receiver<()>) -> F,
    ) where
        F: Future<Output = Result<T>> + Send + 'static,
    {
        let (cancel, rx) = oneshot::channel();
        let id = self.tasks.spawn(read(rx)).id();
        self.reads.insert(
            id,
            Read {
                stream_id,
                index,
                cancel: Some(cancel),
            },
        );
    }

    // Keep cancelled tasks charged against the receive budget until they actually exit.
    pub(super) async fn join_next(&mut self) -> Option<Result<(u64, u64, Result<T>), JoinError>> {
        while let Some(joined) = self.tasks.join_next_with_id().await {
            let id = match &joined {
                Ok((id, _)) => *id,
                Err(err) => err.id(),
            };
            let Some(read) = self.reads.remove(&id) else {
                tracing::warn!(%id, "video task completed without a matching read");
                continue;
            };
            return Some(joined.map(|(_, result)| (read.stream_id, read.index, result)));
        }
        None
    }

    pub(super) fn cancel_oldest(&mut self) -> Option<u64> {
        let read = self
            .reads
            .values_mut()
            .filter(|read| read.cancel.as_ref().is_some_and(|tx| !tx.is_closed()))
            .min_by_key(|read| read.stream_id)?;
        let _ = read.cancel.take()?.send(());
        Some(read.stream_id)
    }

    pub(super) fn cancel_below(&mut self, idr_sid: u64) {
        for read in self.reads.values_mut().filter(|r| r.stream_id < idr_sid) {
            if let Some(tx) = read.cancel.take() {
                let _ = tx.send(());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn missing_read_does_not_hide_other_completions() {
        let mut reads = InFlightVideoReads::new();
        reads.tasks.spawn(async { Ok(1) });
        reads.spawn(11, 2, |_| async { Ok(42) });
        let (sid, idx, value) = reads.join_next().await.unwrap().unwrap();
        assert_eq!((sid, idx, value.unwrap()), (11, 2, 42));
        assert!(reads.join_next().await.is_none());
        assert!(reads.is_empty() && reads.reads.is_empty());
    }

    #[tokio::test]
    async fn normal_error_panic_and_abort_reap_read_handles() {
        let mut reads = InFlightVideoReads::new();
        reads.spawn(11, 2, |_| async { Ok(42) });
        let (sid, idx, value) = reads.join_next().await.unwrap().unwrap();
        assert_eq!((sid, idx, value.unwrap()), (11, 2, 42));
        assert!(reads.reads.is_empty());
        reads.spawn(15, 3, |_| async { anyhow::bail!("read error") });
        assert!(reads.join_next().await.unwrap().unwrap().2.is_err());
        assert!(reads.reads.is_empty());
        reads.spawn(19, 4, |_| async { panic!("injected reader panic") });
        assert!(reads.join_next().await.unwrap().unwrap_err().is_panic());
        assert!(reads.reads.is_empty());
        reads.spawn(23, 5, |_| std::future::pending());
        reads.tasks.abort_all();
        assert!(reads.join_next().await.unwrap().unwrap_err().is_cancelled());
        assert!(reads.is_empty() && reads.reads.is_empty());
    }

    #[tokio::test]
    async fn cancel_minimum_then_only_streams_below_idr() {
        let mut reads = InFlightVideoReads::new();
        for sid in [19, 7, 15, 11] {
            reads.spawn(sid, sid / 4, |cancel| async move {
                cancel.await?;
                Ok(())
            });
        }
        assert_eq!(reads.cancel_oldest(), Some(7));
        assert_eq!(reads.len(), 4);
        assert_eq!(reads.join_next().await.unwrap().unwrap().0, 7);
        reads.cancel_below(19);
        assert_eq!(
            reads.reads.values().filter(|r| r.cancel.is_some()).count(),
            1
        );
        let mut done = [
            reads.join_next().await.unwrap().unwrap().0,
            reads.join_next().await.unwrap().unwrap().0,
        ];
        done.sort();
        assert_eq!(done, [11, 15]);
        assert_eq!(reads.cancel_oldest(), Some(19));
        assert_eq!(reads.cancel_oldest(), None);
        assert_eq!(reads.join_next().await.unwrap().unwrap().0, 19);
        assert!(reads.reads.is_empty());
    }
}
