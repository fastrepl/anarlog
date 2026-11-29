use std::sync::Arc;

use axum::extract::ws::Message;
use futures_util::{SinkExt, StreamExt};
use tokio_tungstenite::tungstenite::Message as TungsteniteMessage;

use super::super::handler::UPSTREAM_READY_TIMEOUT;
use super::super::pending::MAX_PENDING_QUEUE_BYTES;
use super::super::types::{
    ClientBinaryMessage, ClientBinaryMessageMapper, ClientMessageFilter, ClientReceiver,
    ClientSender, DEFAULT_CLOSE_CODE, ReadyNotifier, ReadyWaiter, ShutdownSignal,
    StartupFailoverState, StartupReplayBuffer, UpstreamEvent, UpstreamReceiver, UpstreamSender,
    convert, is_retryable_startup_close_code, wait_until_ready,
};
use super::coordinator::SplitEvent;

enum UpstreamWriteOutcome {
    Sent,
    Failed,
    Shutdown,
}

/// Upstream sink that buffers payloads until the upstream has acknowledged readiness.
pub(super) struct GatedUpstream {
    inner: UpstreamSender,
    ready: ReadyWaiter,
    queued: Vec<TungsteniteMessage>,
    queued_bytes: usize,
}

impl GatedUpstream {
    pub(super) fn new(inner: UpstreamSender, ready: ReadyWaiter) -> Self {
        Self {
            inner,
            ready,
            queued: Vec::new(),
            queued_bytes: 0,
        }
    }

    pub(super) fn is_ready(&self) -> bool {
        *self.ready.borrow()
    }

    pub(super) async fn wait_ready(&mut self) {
        wait_until_ready(&mut self.ready).await
    }

    async fn send_interruptible(
        &mut self,
        message: TungsteniteMessage,
        shutdown_rx: &mut tokio::sync::broadcast::Receiver<ShutdownSignal>,
    ) -> UpstreamWriteOutcome {
        if self.is_ready() {
            return self.flush_interruptible(Some(message), shutdown_rx).await;
        }
        let size = message.len();
        if self.queued_bytes + size > MAX_PENDING_QUEUE_BYTES {
            return UpstreamWriteOutcome::Failed;
        }
        self.queued_bytes += size;
        self.queued.push(message);
        UpstreamWriteOutcome::Sent
    }

    pub(super) async fn send_now(&mut self, message: TungsteniteMessage) -> Result<(), ()> {
        self.inner.send(message).await.map_err(|_| ())
    }

    async fn flush_interruptible(
        &mut self,
        tail: Option<TungsteniteMessage>,
        shutdown_rx: &mut tokio::sync::broadcast::Receiver<ShutdownSignal>,
    ) -> UpstreamWriteOutcome {
        let queued = std::mem::take(&mut self.queued);
        self.queued_bytes = 0;
        for message in queued.into_iter().chain(tail) {
            let outcome = tokio::select! {
                biased;
                _ = shutdown_rx.recv() => UpstreamWriteOutcome::Shutdown,
                result = self.inner.send(message) => match result {
                    Ok(()) => UpstreamWriteOutcome::Sent,
                    Err(_) => UpstreamWriteOutcome::Failed,
                },
            };
            if !matches!(outcome, UpstreamWriteOutcome::Sent) {
                return outcome;
            }
        }
        UpstreamWriteOutcome::Sent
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

    for frame in interleaved.chunks_exact(FRAME_BYTES) {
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

pub(super) async fn send_text(client_tx: &mut ClientSender, text: String) -> bool {
    client_tx.send(Message::Text(text.into())).await.is_ok()
}

async fn handle_upstream_send_failed(
    shutdown_tx: &tokio::sync::broadcast::Sender<ShutdownSignal>,
    event_tx: &tokio::sync::mpsc::Sender<SplitEvent>,
    startup_failover: &StartupFailoverState,
) -> bool {
    if startup_failover.trigger("upstream_send_failed") {
        let _ = shutdown_tx.send(ShutdownSignal::Failover);
        return true;
    }
    if startup_failover.is_triggered() {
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
                if !startup_failover.disable() {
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
            let to_upstream = |data: Vec<u8>| {
                let mapped = match client_binary_message_mapper.as_ref() {
                    Some(mapper) => mapper(data)?,
                    None => ClientBinaryMessage::Binary(data),
                };

                Some(match mapped {
                    ClientBinaryMessage::Text(text) => TungsteniteMessage::Text(text.into()),
                    ClientBinaryMessage::Binary(data) => TungsteniteMessage::Binary(data.into()),
                })
            };

            let Some(mic_message) = to_upstream(mic) else {
                return false;
            };
            let Some(spk_message) = to_upstream(spk) else {
                return false;
            };

            match mic_tx.send_interruptible(mic_message, shutdown_rx).await {
                UpstreamWriteOutcome::Sent => {}
                UpstreamWriteOutcome::Shutdown => return true,
                UpstreamWriteOutcome::Failed => {
                    return handle_upstream_send_failed(shutdown_tx, event_tx, startup_failover)
                        .await;
                }
            }
            match spk_tx.send_interruptible(spk_message, shutdown_rx).await {
                UpstreamWriteOutcome::Sent => false,
                UpstreamWriteOutcome::Shutdown => true,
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
                    .send_interruptible(TungsteniteMessage::Text(text.into()), shutdown_rx)
                    .await
                {
                    UpstreamWriteOutcome::Sent => {}
                    UpstreamWriteOutcome::Shutdown => return true,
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
                    .send_interruptible(TungsteniteMessage::Text(text.into()), shutdown_rx)
                    .await
                {
                    UpstreamWriteOutcome::Sent => {}
                    UpstreamWriteOutcome::Shutdown => return true,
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
    event_tx: tokio::sync::mpsc::Sender<SplitEvent>,
    replay_messages: Vec<Message>,
    startup_failover: Arc<StartupFailoverState>,
) -> (ClientReceiver, StartupReplayBuffer) {
    let mut shutdown_rx = shutdown_tx.subscribe();
    let mut startup_replay = StartupReplayBuffer::new(replay_messages);
    let ready_deadline = tokio::time::sleep(UPSTREAM_READY_TIMEOUT);
    tokio::pin!(ready_deadline);

    for idx in 0..startup_replay.messages().len() {
        if startup_failover.is_triggered() {
            return (client_rx, startup_replay);
        }
        if let Ok(signal) = shutdown_rx.try_recv() {
            if let ShutdownSignal::Close { code, reason } = signal {
                let close = convert::to_tungstenite_close(code, reason);
                let _ = mic_tx.send_now(close.clone()).await;
                let _ = spk_tx.send_now(close).await;
            }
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

    if !startup_failover.buffers_replay()
        || (!startup_failover.is_armed() && !startup_failover.is_triggered())
    {
        startup_replay.clear();
    }

    loop {
        tokio::select! {
            biased;
            result = shutdown_rx.recv() => {
                if let Ok(ShutdownSignal::Close { code, reason }) = result {
                    let close = convert::to_tungstenite_close(code, reason);
                    let _ = mic_tx.send_now(close.clone()).await;
                    let _ = spk_tx.send_now(close).await;
                }
                break;
            },
            _ = mic_tx.wait_ready(), if !mic_tx.is_ready() => {
                match mic_tx.flush_interruptible(None, &mut shutdown_rx).await {
                    UpstreamWriteOutcome::Sent => {}
                    UpstreamWriteOutcome::Shutdown => break,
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
                match spk_tx.flush_interruptible(None, &mut shutdown_rx).await {
                    UpstreamWriteOutcome::Sent => {}
                    UpstreamWriteOutcome::Shutdown => break,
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
                if startup_failover.trigger("upstream_ready_timeout") {
                    tracing::warn!(
                        error.type = "upstream_ready_timeout",
                        anarlog.timeout_ms = UPSTREAM_READY_TIMEOUT.as_millis() as u64,
                        "startup_upstream_ready_timeout_failing_over"
                    );
                    let _ = shutdown_tx.send(ShutdownSignal::Failover);
                    break;
                }
                if !startup_failover.disable() {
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
                    if !startup_failover.disable() {
                        break;
                    }
                    let _ = event_tx.send(SplitEvent::ClientClosed).await;
                    break;
                };

                let msg = match msg_result {
                    Ok(msg) => msg,
                    Err(_) => {
                        if !startup_failover.disable() {
                            break;
                        }
                        let _ = event_tx.send(SplitEvent::ClientClosed).await;
                        break;
                    }
                };

                match msg {
                    Message::Binary(_) | Message::Text(_) => {
                        startup_replay.record_or_disable(&msg, &startup_failover);
                        if startup_failover.is_triggered() {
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
                        if !startup_failover.disable() {
                            break;
                        }
                        let (code, reason) = convert::extract_axum_close(frame, "client_closed");
                        let close = convert::to_tungstenite_close(code, reason);
                        let _ = mic_tx.send_now(close.clone()).await;
                        let _ = spk_tx.send_now(close).await;
                        let _ = event_tx.send(SplitEvent::ClientClosed).await;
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
    shutdown_tx: tokio::sync::broadcast::Sender<ShutdownSignal>,
    mut readiness: Option<(UpstreamEvent, ReadyNotifier)>,
    completion: Option<&UpstreamEvent>,
) {
    let mut shutdown_rx = shutdown_tx.subscribe();

    loop {
        tokio::select! {
            biased;
            _ = shutdown_rx.recv() => break,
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
