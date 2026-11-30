use std::sync::Arc;

use axum::extract::ws::Message;
use futures_util::{SinkExt, StreamExt};
use tokio_tungstenite::tungstenite::Message as TungsteniteMessage;

use super::super::handler::UPSTREAM_READY_TIMEOUT;
use super::super::pending::{FlushError, PendingItem, PendingQueue};
use super::super::types::{
    ClientBinaryMessage, ClientBinaryMessageMapper, ClientMessageFilter, ClientReceiver,
    DEFAULT_CLOSE_CODE, ReadyNotifier, ReadyWaiter, ReplayObservation, ShutdownSignal,
    StartupFailoverState, StartupReplayBuffer, UpstreamEvent, UpstreamReceiver, UpstreamSender,
    convert, is_retryable_startup_close_code, recv_shutdown, send_upstream_close_best_effort,
    wait_until_ready,
};
use super::coordinator::SplitEvent;

enum UpstreamWriteOutcome {
    Sent,
    Failed,
    Shutdown(Option<ShutdownSignal>),
}

enum GatedUpstreamState {
    WaitingForReady {
        ready: ReadyWaiter,
        pending: PendingQueue,
    },
    Ready,
}

/// Upstream sink that explicitly transitions from `WaitingForReady` (bounded FIFO queue)
/// to `Ready` once the upstream acknowledges readiness.
pub(super) struct GatedUpstream {
    inner: UpstreamSender,
    state: GatedUpstreamState,
}

impl GatedUpstream {
    pub(super) fn new(inner: UpstreamSender, ready: ReadyWaiter) -> Self {
        let state = if *ready.borrow() {
            GatedUpstreamState::Ready
        } else {
            GatedUpstreamState::WaitingForReady {
                ready,
                pending: PendingQueue::default(),
            }
        };
        Self { inner, state }
    }

    pub(super) fn is_ready(&self) -> bool {
        matches!(self.state, GatedUpstreamState::Ready)
    }

    pub(super) async fn wait_ready(&mut self) {
        if let GatedUpstreamState::WaitingForReady { ready, .. } = &mut self.state {
            wait_until_ready(ready).await;
        }
    }

    async fn send_ready_item(
        &mut self,
        item: PendingItem,
        shutdown_rx: &mut tokio::sync::broadcast::Receiver<ShutdownSignal>,
    ) -> UpstreamWriteOutcome {
        let msg = item.into_tungstenite_message();
        tokio::select! {
            biased;
            signal = recv_shutdown(shutdown_rx) => UpstreamWriteOutcome::Shutdown(signal),
            result = self.inner.send(msg) => match result {
                Ok(()) => UpstreamWriteOutcome::Sent,
                Err(_) => UpstreamWriteOutcome::Failed,
            },
        }
    }

    async fn send_interruptible(
        &mut self,
        item: PendingItem,
        shutdown_rx: &mut tokio::sync::broadcast::Receiver<ShutdownSignal>,
    ) -> UpstreamWriteOutcome {
        match &mut self.state {
            GatedUpstreamState::WaitingForReady { ready, pending } => {
                if *ready.borrow() {
                    match self.mark_ready_and_flush(shutdown_rx).await {
                        UpstreamWriteOutcome::Sent => self.send_ready_item(item, shutdown_rx).await,
                        outcome => outcome,
                    }
                } else if pending.enqueue(item).is_err() {
                    UpstreamWriteOutcome::Failed
                } else {
                    UpstreamWriteOutcome::Sent
                }
            }
            GatedUpstreamState::Ready => self.send_ready_item(item, shutdown_rx).await,
        }
    }

    async fn mark_ready_and_flush(
        &mut self,
        shutdown_rx: &mut tokio::sync::broadcast::Receiver<ShutdownSignal>,
    ) -> UpstreamWriteOutcome {
        let GatedUpstreamState::WaitingForReady { mut pending, .. } =
            std::mem::replace(&mut self.state, GatedUpstreamState::Ready)
        else {
            return UpstreamWriteOutcome::Sent;
        };

        match pending.flush_to(&mut self.inner, shutdown_rx).await {
            Ok(()) => UpstreamWriteOutcome::Sent,
            Err(FlushError::SendFailed) => UpstreamWriteOutcome::Failed,
            Err(FlushError::Shutdown(signal)) => UpstreamWriteOutcome::Shutdown(signal),
        }
    }

    pub(super) async fn send_close_best_effort(&mut self, code: u16, reason: String) {
        send_upstream_close_best_effort(&mut self.inner, code, reason).await;
    }
}

const SAMPLE_BYTES: usize = 2;
const FRAME_BYTES: usize = SAMPLE_BYTES * 2;
const UPSTREAM_DISCONNECTED_REASON: &str = "upstream_disconnected";
const UPSTREAM_SEND_FAILED_REASON: &str = "upstream_send_failed";

fn proxy_debug_enabled() -> bool {
    std::env::var("LISTENER_DEBUG")
        .map(|value| !value.is_empty() && value != "0" && value != "false")
        .unwrap_or(false)
}

pub(super) fn deinterleave(interleaved: &[u8]) -> (Vec<u8>, Vec<u8>) {
    let num_frames = interleaved.len() / FRAME_BYTES;
    let mut ch0 = Vec::with_capacity(num_frames * SAMPLE_BYTES);
    let mut ch1 = Vec::with_capacity(num_frames * SAMPLE_BYTES);

    for frame in interleaved.as_chunks::<FRAME_BYTES>().0 {
        ch0.extend_from_slice(&frame[..SAMPLE_BYTES]);
        ch1.extend_from_slice(&frame[SAMPLE_BYTES..]);
    }

    (ch0, ch1)
}

fn upstream_disconnected_signal() -> ShutdownSignal {
    ShutdownSignal::Close {
        code: DEFAULT_CLOSE_CODE,
        reason: UPSTREAM_DISCONNECTED_REASON.to_string(),
    }
}

fn upstream_send_failed_signal() -> ShutdownSignal {
    ShutdownSignal::Close {
        code: DEFAULT_CLOSE_CODE,
        reason: UPSTREAM_SEND_FAILED_REASON.to_string(),
    }
}

fn upstream_receive_error_signal(error: &impl std::fmt::Display) -> ShutdownSignal {
    ShutdownSignal::Close {
        code: DEFAULT_CLOSE_CODE,
        reason: format!("upstream_error: {error}"),
    }
}

async fn close_split_upstreams_best_effort(
    mic_tx: &mut GatedUpstream,
    spk_tx: &mut GatedUpstream,
    code: u16,
    reason: String,
) {
    tokio::join!(
        mic_tx.send_close_best_effort(code, reason.clone()),
        spk_tx.send_close_best_effort(code, reason),
    );
}

async fn forward_shutdown_close(
    mic_tx: &mut GatedUpstream,
    spk_tx: &mut GatedUpstream,
    signal: Option<ShutdownSignal>,
) {
    if let Some(ShutdownSignal::Close { code, reason }) = signal {
        close_split_upstreams_best_effort(mic_tx, spk_tx, code, reason).await;
    }
}

async fn handle_upstream_send_failed(
    shutdown_tx: &tokio::sync::broadcast::Sender<ShutdownSignal>,
    event_tx: &tokio::sync::mpsc::Sender<SplitEvent>,
    startup_failover: &StartupFailoverState,
) -> bool {
    if startup_failover.trigger("upstream_send_failed", None).await {
        let _ = shutdown_tx.send(ShutdownSignal::Failover);
        return true;
    }
    if startup_failover.is_failed_over() {
        return true;
    }
    let _ = event_tx
        .send(SplitEvent::Fatal {
            signal: upstream_send_failed_signal(),
            retryable_startup: false,
        })
        .await;
    true
}

#[allow(clippy::too_many_arguments)]
async fn forward_split_data_message(
    msg: Message,
    mic_tx: &mut GatedUpstream,
    spk_tx: &mut GatedUpstream,
    client_message_filters: &[Option<ClientMessageFilter>; 2],
    client_binary_message_mapper: &Option<ClientBinaryMessageMapper>,
    shutdown_tx: &tokio::sync::broadcast::Sender<ShutdownSignal>,
    shutdown_rx: &mut tokio::sync::broadcast::Receiver<ShutdownSignal>,
    event_tx: &tokio::sync::mpsc::Sender<SplitEvent>,
    startup_failover: &StartupFailoverState,
) -> bool {
    match msg {
        Message::Binary(bytes) => {
            if bytes.len() % FRAME_BYTES != 0 {
                if startup_failover.disarm().is_failed_over() {
                    return true;
                }
                tracing::error!(
                    anarlog.payload.size_bytes = bytes.len(),
                    "invalid_stereo_frame_alignment"
                );
                let _ = event_tx
                    .send(SplitEvent::Fatal {
                        signal: ShutdownSignal::Close {
                            code: DEFAULT_CLOSE_CODE,
                            reason: "invalid_stereo_frame_alignment".to_string(),
                        },
                        retryable_startup: false,
                    })
                    .await;
                return true;
            }

            let (mic, spk) = deinterleave(&bytes);
            let to_pending_item = |data: Vec<u8>| {
                let mapped = match client_binary_message_mapper.as_ref() {
                    Some(mapper) => mapper(data)?,
                    None => ClientBinaryMessage::Binary(data),
                };

                Some(match mapped {
                    ClientBinaryMessage::Text(text) => PendingItem::Text(text),
                    ClientBinaryMessage::Binary(data) => PendingItem::Binary(data),
                })
            };

            let Some(mic_item) = to_pending_item(mic) else {
                return false;
            };
            let Some(spk_item) = to_pending_item(spk) else {
                return false;
            };

            match mic_tx.send_interruptible(mic_item, shutdown_rx).await {
                UpstreamWriteOutcome::Sent => {}
                UpstreamWriteOutcome::Shutdown(signal) => {
                    forward_shutdown_close(mic_tx, spk_tx, signal).await;
                    return true;
                }
                UpstreamWriteOutcome::Failed => {
                    return handle_upstream_send_failed(shutdown_tx, event_tx, startup_failover)
                        .await;
                }
            }
            match spk_tx.send_interruptible(spk_item, shutdown_rx).await {
                UpstreamWriteOutcome::Sent => false,
                UpstreamWriteOutcome::Shutdown(signal) => {
                    forward_shutdown_close(mic_tx, spk_tx, signal).await;
                    true
                }
                UpstreamWriteOutcome::Failed => {
                    handle_upstream_send_failed(shutdown_tx, event_tx, startup_failover).await
                }
            }
        }
        Message::Text(text) => {
            let text_str = text.to_string();
            let is_finalize = matches!(
                serde_json::from_str::<owhisper_interface::ControlMessage>(&text_str),
                Ok(owhisper_interface::ControlMessage::Finalize)
            );
            let apply = |filter: &Option<ClientMessageFilter>| match filter {
                Some(filter) => filter(text_str.clone()),
                None => Some(text_str.clone()),
            };
            let mic_forwarded = apply(&client_message_filters[0]);
            let spk_forwarded = apply(&client_message_filters[1]);
            if mic_forwarded.is_none() && spk_forwarded.is_none() {
                return false;
            }

            if is_finalize && event_tx.send(SplitEvent::FinalizeRequested).await.is_err() {
                return true;
            }

            if let Some(text) = mic_forwarded {
                match mic_tx
                    .send_interruptible(PendingItem::Text(text), shutdown_rx)
                    .await
                {
                    UpstreamWriteOutcome::Sent => {}
                    UpstreamWriteOutcome::Shutdown(signal) => {
                        forward_shutdown_close(mic_tx, spk_tx, signal).await;
                        return true;
                    }
                    UpstreamWriteOutcome::Failed => {
                        return handle_upstream_send_failed(
                            shutdown_tx,
                            event_tx,
                            startup_failover,
                        )
                        .await;
                    }
                }
            }
            if let Some(text) = spk_forwarded {
                match spk_tx
                    .send_interruptible(PendingItem::Text(text), shutdown_rx)
                    .await
                {
                    UpstreamWriteOutcome::Sent => {}
                    UpstreamWriteOutcome::Shutdown(signal) => {
                        forward_shutdown_close(mic_tx, spk_tx, signal).await;
                        return true;
                    }
                    UpstreamWriteOutcome::Failed => {
                        return handle_upstream_send_failed(
                            shutdown_tx,
                            event_tx,
                            startup_failover,
                        )
                        .await;
                    }
                }
            }
            false
        }
        _ => false,
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn relay_client_to_upstreams(
    mut client_rx: ClientReceiver,
    mut mic_tx: GatedUpstream,
    mut spk_tx: GatedUpstream,
    client_message_filters: [Option<ClientMessageFilter>; 2],
    client_binary_message_mapper: Option<ClientBinaryMessageMapper>,
    shutdown_tx: tokio::sync::broadcast::Sender<ShutdownSignal>,
    mut shutdown_rx: tokio::sync::broadcast::Receiver<ShutdownSignal>,
    event_tx: tokio::sync::mpsc::Sender<SplitEvent>,
    replay_messages: Vec<Message>,
    startup_failover: Arc<StartupFailoverState>,
) -> (ClientReceiver, StartupReplayBuffer) {
    let mut startup_replay = StartupReplayBuffer::new(replay_messages);
    let ready_deadline = tokio::time::sleep(UPSTREAM_READY_TIMEOUT);
    tokio::pin!(ready_deadline);

    for idx in 0..startup_replay.messages().len() {
        if startup_failover.is_failed_over() {
            return (client_rx, startup_replay);
        }
        if let Ok(signal) = shutdown_rx.try_recv() {
            forward_shutdown_close(&mut mic_tx, &mut spk_tx, Some(signal)).await;
            return (client_rx, startup_replay);
        }

        let msg = startup_replay.messages()[idx].clone();
        if forward_split_data_message(
            msg,
            &mut mic_tx,
            &mut spk_tx,
            &client_message_filters,
            &client_binary_message_mapper,
            &shutdown_tx,
            &mut shutdown_rx,
            &event_tx,
            &startup_failover,
        )
        .await
        {
            return (client_rx, startup_replay);
        }
    }

    if !startup_failover.buffers_replay() {
        startup_replay.clear();
    }

    loop {
        tokio::select! {
            biased;
            signal = recv_shutdown(&mut shutdown_rx) => {
                forward_shutdown_close(&mut mic_tx, &mut spk_tx, signal).await;
                break;
            },
            _ = mic_tx.wait_ready(), if !mic_tx.is_ready() => {
                match mic_tx.mark_ready_and_flush(&mut shutdown_rx).await {
                    UpstreamWriteOutcome::Sent => {}
                    UpstreamWriteOutcome::Shutdown(signal) => {
                        forward_shutdown_close(&mut mic_tx, &mut spk_tx, signal).await;
                        break;
                    }
                    UpstreamWriteOutcome::Failed => {
                        let _ = handle_upstream_send_failed(
                            &shutdown_tx,
                            &event_tx,
                            &startup_failover,
                        )
                        .await;
                        break;
                    }
                }
            },
            _ = spk_tx.wait_ready(), if !spk_tx.is_ready() => {
                match spk_tx.mark_ready_and_flush(&mut shutdown_rx).await {
                    UpstreamWriteOutcome::Sent => {}
                    UpstreamWriteOutcome::Shutdown(signal) => {
                        forward_shutdown_close(&mut mic_tx, &mut spk_tx, signal).await;
                        break;
                    }
                    UpstreamWriteOutcome::Failed => {
                        let _ = handle_upstream_send_failed(
                            &shutdown_tx,
                            &event_tx,
                            &startup_failover,
                        )
                        .await;
                        break;
                    }
                }
            },
            _ = &mut ready_deadline, if !mic_tx.is_ready() || !spk_tx.is_ready() => {
                if startup_failover.trigger("upstream_ready_timeout", None).await {
                    tracing::warn!(
                        error.type = "upstream_ready_timeout",
                        anarlog.timeout_ms = UPSTREAM_READY_TIMEOUT.as_millis() as u64,
                        "startup_upstream_ready_timeout_failing_over"
                    );
                    let _ = shutdown_tx.send(ShutdownSignal::Failover);
                    break;
                }
                if let Ok(signal) = shutdown_rx.try_recv() {
                    forward_shutdown_close(&mut mic_tx, &mut spk_tx, Some(signal)).await;
                    break;
                }
                if startup_failover.disarm().is_failed_over() {
                    break;
                }
                tracing::error!(
                    error.type = "upstream_ready_timeout",
                    anarlog.timeout_ms = UPSTREAM_READY_TIMEOUT.as_millis() as u64,
                    "upstream_ready_timeout"
                );
                let _ = event_tx
                    .send(SplitEvent::Fatal {
                        signal: ShutdownSignal::Close {
                            code: DEFAULT_CLOSE_CODE,
                            reason: "upstream_ready_timeout".to_string(),
                        },
                        retryable_startup: false,
                    })
                    .await;
                break;
            },
            msg_opt = client_rx.next() => {
                let Some(msg_result) = msg_opt else {
                    if startup_failover.disarm().is_failed_over() {
                        break;
                    }
                    let _ = event_tx
                        .send(SplitEvent::ClientClosed {
                            code: DEFAULT_CLOSE_CODE,
                            reason: "client_disconnected".to_string(),
                        })
                        .await;
                    break;
                };

                let msg = match msg_result {
                    Ok(msg) => msg,
                    Err(_) => {
                        if startup_failover.disarm().is_failed_over() {
                            break;
                        }
                        let _ = event_tx
                            .send(SplitEvent::ClientClosed {
                                code: DEFAULT_CLOSE_CODE,
                                reason: "client_error".to_string(),
                            })
                            .await;
                        break;
                    }
                };

                match msg {
                    Message::Binary(_) | Message::Text(_) => {
                        if startup_replay.record_or_disarm(&msg, &startup_failover)
                            == ReplayObservation::StopForFailover
                        {
                            break;
                        }
                        if forward_split_data_message(
                            msg,
                            &mut mic_tx,
                            &mut spk_tx,
                            &client_message_filters,
                            &client_binary_message_mapper,
                            &shutdown_tx,
                            &mut shutdown_rx,
                            &event_tx,
                            &startup_failover,
                        )
                        .await
                        {
                            break;
                        }
                    }
                    Message::Close(frame) => {
                        if startup_failover.disarm().is_failed_over() {
                            break;
                        }
                        let (code, reason) = convert::extract_axum_close(frame, "client_closed");
                        let _ = event_tx
                            .send(SplitEvent::ClientClosed {
                                code,
                                reason: reason.clone(),
                            })
                            .await;
                        close_split_upstreams_best_effort(&mut mic_tx, &mut spk_tx, code, reason)
                            .await;
                        break;
                    }
                    _ => {}
                }
            }
        }
    }

    (client_rx, startup_replay)
}

pub(super) async fn relay_upstream_to_events(
    upstream_rx: &mut UpstreamReceiver,
    channel: usize,
    event_tx: tokio::sync::mpsc::Sender<SplitEvent>,
    mut shutdown_rx: tokio::sync::broadcast::Receiver<ShutdownSignal>,
    mut readiness: Option<(UpstreamEvent, ReadyNotifier)>,
    completion: Option<&UpstreamEvent>,
) {
    loop {
        tokio::select! {
            biased;
            _ = recv_shutdown(&mut shutdown_rx) => break,
            msg_opt = upstream_rx.next() => {
                let Some(msg_result) = msg_opt else {
                    let _ = event_tx
                        .send(SplitEvent::Fatal {
                            signal: upstream_disconnected_signal(),
                            retryable_startup: false,
                        })
                        .await;
                    break;
                };

                let msg = match msg_result {
                    Ok(msg) => msg,
                    Err(error) => {
                        let _ = event_tx
                            .send(SplitEvent::Fatal {
                                signal: upstream_receive_error_signal(&error),
                                retryable_startup: true,
                            })
                            .await;
                        break;
                    }
                };

                match msg {
                    TungsteniteMessage::Text(text) => {
                        if readiness.as_ref().is_some_and(|(r, _)| r.matches(text.as_str()))
                            && let Some((_, notifier)) = readiness.take()
                        {
                            let _ = notifier.send(true);
                        }
                        if proxy_debug_enabled() {
                            tracing::info!(
                                anarlog.stream.channel = channel,
                                anarlog.payload.size_bytes = text.len(),
                                raw = %text,
                                "channel_split_upstream_text"
                            );
                        }
                        let completed = completion.is_some_and(|c| c.matches(text.as_str()));
                        if event_tx
                            .send(SplitEvent::Text {
                                channel,
                                raw: text.to_string(),
                            })
                            .await
                            .is_err()
                        {
                            break;
                        }
                        if completed {
                            let _ = event_tx
                                .send(SplitEvent::UpstreamClosed {
                                    channel,
                                    code: 1000,
                                    reason: "upstream_task_finished".to_string(),
                                    retryable_startup: false,
                                })
                                .await;
                            break;
                        }
                    }
                    TungsteniteMessage::Close(frame) => {
                        let retryable_startup = frame
                            .as_ref()
                            .is_some_and(|frame| is_retryable_startup_close_code(u16::from(frame.code)));
                        let (code, reason) =
                            convert::extract_tungstenite_close(frame, "upstream_closed");
                        let _ = event_tx
                            .send(SplitEvent::UpstreamClosed {
                                channel,
                                code,
                                reason,
                                retryable_startup,
                            })
                            .await;
                        break;
                    }
                    TungsteniteMessage::Ping(_)
                    | TungsteniteMessage::Pong(_)
                    | TungsteniteMessage::Binary(_)
                    | TungsteniteMessage::Frame(_) => {}
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relay::types::DEFAULT_CLOSE_CODE;

    #[test]
    fn deinterleave_splits_stereo_frames() {
        let mic: [u8; 2] = [0x01, 0x00];
        let spk: [u8; 2] = [0x02, 0x00];
        let interleaved = [mic[0], mic[1], spk[0], spk[1]];

        let (ch0, ch1) = deinterleave(&interleaved);
        assert_eq!(ch0, mic);
        assert_eq!(ch1, spk);

        let interleaved = [0x01, 0x00, 0x02, 0x00, 0x03, 0x00, 0x04, 0x00];
        let (ch0, ch1) = deinterleave(&interleaved);
        assert_eq!(ch0, [0x01, 0x00, 0x03, 0x00]);
        assert_eq!(ch1, [0x02, 0x00, 0x04, 0x00]);

        let (ch0, ch1) = deinterleave(&[]);
        assert!(ch0.is_empty());
        assert!(ch1.is_empty());
    }

    #[test]
    fn upstream_failures_map_to_structured_close_signals() {
        assert!(matches!(
            upstream_disconnected_signal(),
            ShutdownSignal::Close { code, reason }
                if code == DEFAULT_CLOSE_CODE && reason == "upstream_disconnected"
        ));

        assert!(matches!(
            upstream_send_failed_signal(),
            ShutdownSignal::Close { code, reason }
                if code == DEFAULT_CLOSE_CODE && reason == "upstream_send_failed"
        ));

        let error = tokio_tungstenite::tungstenite::Error::ConnectionClosed;
        let ShutdownSignal::Close { code, reason } = upstream_receive_error_signal(&error) else {
            panic!("expected structured close signal");
        };

        assert_eq!(code, DEFAULT_CLOSE_CODE);
        assert_eq!(reason, format!("upstream_error: {error}"));
    }
}
