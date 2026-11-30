use std::collections::VecDeque;

use futures_util::{Sink, SinkExt};
use tokio_tungstenite::tungstenite::Message as TungsteniteMessage;

use super::types::{ShutdownSignal, recv_shutdown};

pub const MAX_PENDING_QUEUE_BYTES: usize = 5 * 1024 * 1024; // 5 MiB

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FlushError {
    SendFailed,
    Shutdown(Option<ShutdownSignal>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PendingItem {
    Text(String),
    Binary(Vec<u8>),
}

impl PendingItem {
    pub fn byte_len(&self) -> usize {
        match self {
            Self::Text(text) => text.len(),
            Self::Binary(data) => data.len(),
        }
    }

    pub fn as_bytes(&self) -> &[u8] {
        match self {
            Self::Text(text) => text.as_bytes(),
            Self::Binary(data) => data.as_slice(),
        }
    }

    pub fn into_tungstenite_message(self) -> TungsteniteMessage {
        match self {
            Self::Text(text) => TungsteniteMessage::Text(text.into()),
            Self::Binary(data) => TungsteniteMessage::Binary(data.into()),
        }
    }
}

#[derive(Default)]
pub struct PendingQueue {
    items: VecDeque<PendingItem>,
    bytes: usize,
}

impl PendingQueue {
    pub fn enqueue(&mut self, item: PendingItem) -> Result<(), &'static str> {
        let size = item.byte_len();
        if size > MAX_PENDING_QUEUE_BYTES {
            return Err("payload_too_large");
        }
        if self.bytes.saturating_add(size) > MAX_PENDING_QUEUE_BYTES {
            return Err("backpressure_limit");
        }
        self.bytes += size;
        self.items.push_back(item);
        Ok(())
    }

    pub async fn flush_to<S>(
        &mut self,
        sender: &mut S,
        shutdown_rx: &mut tokio::sync::broadcast::Receiver<ShutdownSignal>,
    ) -> Result<(), FlushError>
    where
        S: Sink<TungsteniteMessage> + Unpin,
    {
        while let Some(item) = self.items.pop_front() {
            self.bytes = self.bytes.saturating_sub(item.byte_len());
            let msg = item.into_tungstenite_message();
            let send_result = tokio::select! {
                biased;
                signal = recv_shutdown(shutdown_rx) => {
                    self.clear();
                    return Err(FlushError::Shutdown(signal));
                }
                result = sender.send(msg) => result,
            };
            if send_result.is_err() {
                self.clear();
                return Err(FlushError::SendFailed);
            }
        }
        Ok(())
    }

    pub fn clear(&mut self) {
        self.items.clear();
        self.bytes = 0;
    }

    #[cfg(test)]
    pub fn total_bytes(&self) -> usize {
        self.bytes
    }

    #[cfg(test)]
    pub fn drain(&mut self) -> impl Iterator<Item = PendingItem> + '_ {
        self.bytes = 0;
        self.items.drain(..)
    }
}

#[cfg(test)]
mod tests {
    use std::pin::Pin;
    use std::task::{Context, Poll};

    use super::*;

    struct BlockingSink {
        sent: Vec<TungsteniteMessage>,
        allow_send: Option<tokio::sync::oneshot::Receiver<()>>,
    }

    impl Sink<TungsteniteMessage> for BlockingSink {
        type Error = ();

        fn poll_ready(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            if let Some(rx) = self.allow_send.as_mut() {
                match Pin::new(rx).poll(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(_) => {
                        self.allow_send = None;
                    }
                }
            }
            Poll::Ready(Ok(()))
        }

        fn start_send(mut self: Pin<&mut Self>, item: TungsteniteMessage) -> Result<(), ()> {
            self.sent.push(item);
            Ok(())
        }

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<(), ()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_close(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<(), ()>> {
            Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn flush_preserves_fifo_order_of_audio_before_finalize_and_close_stream() {
        let mut queue = PendingQueue::default();
        assert!(queue.enqueue(PendingItem::Binary(vec![1, 2, 3, 4])).is_ok());
        assert!(queue.enqueue(PendingItem::Binary(vec![5, 6, 7, 8])).is_ok());
        assert!(
            queue
                .enqueue(PendingItem::Text(r#"{"type":"Finalize"}"#.to_string()))
                .is_ok()
        );
        assert!(
            queue
                .enqueue(PendingItem::Text(r#"{"type":"CloseStream"}"#.to_string()))
                .is_ok()
        );

        let (_shutdown_tx, mut shutdown_rx) = tokio::sync::broadcast::channel::<ShutdownSignal>(4);
        let mut sink = BlockingSink {
            sent: Vec::new(),
            allow_send: None,
        };

        assert_eq!(queue.flush_to(&mut sink, &mut shutdown_rx).await, Ok(()));
        assert_eq!(queue.total_bytes(), 0);
        assert_eq!(sink.sent.len(), 4);
        assert!(
            matches!(&sink.sent[0], TungsteniteMessage::Binary(b) if b.as_ref() == [1, 2, 3, 4])
        );
        assert!(
            matches!(&sink.sent[1], TungsteniteMessage::Binary(b) if b.as_ref() == [5, 6, 7, 8])
        );
        assert!(
            matches!(&sink.sent[2], TungsteniteMessage::Text(t) if t.as_str() == r#"{"type":"Finalize"}"#)
        );
        assert!(
            matches!(&sink.sent[3], TungsteniteMessage::Text(t) if t.as_str() == r#"{"type":"CloseStream"}"#)
        );
    }

    #[tokio::test]
    async fn flush_preserves_shutdown_close_signal_instead_of_swallowing_it() {
        let mut queue = PendingQueue::default();
        assert!(queue.enqueue(PendingItem::Binary(vec![1, 2, 3, 4])).is_ok());

        let (shutdown_tx, mut shutdown_rx) = tokio::sync::broadcast::channel::<ShutdownSignal>(4);
        let (_release_tx, release_rx) = tokio::sync::oneshot::channel();
        let mut sink = BlockingSink {
            sent: Vec::new(),
            allow_send: Some(release_rx),
        };

        let expected = ShutdownSignal::Close {
            code: 4401,
            reason: "provider error".to_string(),
        };
        let _ = shutdown_tx.send(expected.clone());

        let err = queue
            .flush_to(&mut sink, &mut shutdown_rx)
            .await
            .expect_err("flush must return shutdown error");
        assert_eq!(err, FlushError::Shutdown(Some(expected)));
        assert_eq!(queue.total_bytes(), 0);
        assert!(sink.sent.is_empty());
    }

    #[test]
    fn rejects_payloads_over_the_per_message_limit() {
        let mut queue = PendingQueue::default();
        assert_eq!(
            queue.enqueue(PendingItem::Binary(vec![0; MAX_PENDING_QUEUE_BYTES + 1])),
            Err("payload_too_large")
        );

        let mut queue = PendingQueue::default();
        assert!(
            queue
                .enqueue(PendingItem::Binary(vec![0; MAX_PENDING_QUEUE_BYTES]))
                .is_ok()
        );
        assert_eq!(queue.total_bytes(), MAX_PENDING_QUEUE_BYTES);
    }

    #[test]
    fn aggregate_backpressure_limit() {
        let mut queue = PendingQueue::default();
        let half_size = MAX_PENDING_QUEUE_BYTES / 2 + 1;
        assert!(
            queue
                .enqueue(PendingItem::Binary(vec![0; half_size]))
                .is_ok()
        );
        assert_eq!(
            queue.enqueue(PendingItem::Binary(vec![0; half_size])),
            Err("backpressure_limit")
        );

        let mut queue = PendingQueue::default();
        let small = PendingItem::Binary(vec![0; 1000]);
        for _ in 0..(MAX_PENDING_QUEUE_BYTES / 1000) {
            assert!(queue.enqueue(small.clone()).is_ok());
        }
        let remaining = MAX_PENDING_QUEUE_BYTES % 1000;
        assert_eq!(
            queue.enqueue(PendingItem::Binary(vec![0; remaining + 1])),
            Err("backpressure_limit")
        );
    }

    #[test]
    fn drain_resets_state() {
        let mut queue = PendingQueue::default();
        assert!(queue.enqueue(PendingItem::Binary(vec![1, 2, 3])).is_ok());
        assert_eq!(queue.total_bytes(), 3);

        let drained: Vec<_> = queue.drain().collect();
        assert_eq!(drained, vec![PendingItem::Binary(vec![1, 2, 3])]);
        assert_eq!(queue.total_bytes(), 0);

        assert!(queue.enqueue(PendingItem::Binary(vec![1, 2, 3])).is_ok());
        assert_eq!(queue.total_bytes(), 3);
    }
}
