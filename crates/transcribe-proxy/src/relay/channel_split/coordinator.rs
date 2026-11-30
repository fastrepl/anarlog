use crate::relay::types::ShutdownSignal;

use super::payload::{FinalizeMode, RewrittenSplitResponse};

#[derive(Debug)]
pub(super) enum SplitEvent {
    FinalizeRequested,
    Text {
        channel: usize,
        raw: String,
    },
    UpstreamClosed {
        channel: usize,
        code: u16,
        reason: String,
        retryable_startup: bool,
    },
    Fatal {
        signal: ShutdownSignal,
        retryable_startup: bool,
    },
    ClientClosed {
        code: u16,
        reason: String,
    },
}

#[allow(clippy::large_enum_variant)]
pub(super) enum CoordinatorAction {
    ForwardText(String),
    ForwardRewritten(RewrittenSplitResponse),
    CloseDownstream { code: u16, reason: String },
    AbortDownstream,
    ShutdownUpstreams(ShutdownSignal),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ChannelPhase {
    Open,
    Closed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SplitChannelState {
    phase: ChannelPhase,
    last_finalize_generation: Option<u64>,
}

impl Default for SplitChannelState {
    fn default() -> Self {
        Self {
            phase: ChannelPhase::Open,
            last_finalize_generation: None,
        }
    }
}

struct PendingFinalize {
    channel: usize,
    generation: u64,
    response: RewrittenSplitResponse,
}

enum PendingFinalizeState {
    Empty,
    Buffered(Box<PendingFinalize>),
    Released { generation: u64 },
}

/// Coordinates two mono upstream streams merged into a single stereo downstream stream.
///
/// Downstream clients treat the proxy as native stereo and stop collecting on the first
/// `from_finalize: true` response. Because split upstreams without an explicit completion
/// event (such as Soniox) can emit multiple finalize-bearing frames before closing, the
/// coordinator keeps the latest finalize-bearing response buffered while its emitting
/// channel remains open, and releases it as terminal once both split upstreams have closed
/// cleanly (including via a configured completion event such as DashScope `task-finished`)
/// or the emitting channel closes cleanly after its sibling has answered the same finalize
/// generation.
pub(super) struct SplitCoordinator {
    channels: [SplitChannelState; 2],
    finalize: PendingFinalizeState,
    current_finalize_generation: u64,
}

impl Default for SplitCoordinator {
    fn default() -> Self {
        Self {
            channels: [SplitChannelState::default(); 2],
            finalize: PendingFinalizeState::Empty,
            current_finalize_generation: 0,
        }
    }
}

impl SplitCoordinator {
    pub(super) fn handle_finalize_requested(&mut self) {
        self.current_finalize_generation += 1;
    }

    pub(super) fn has_committing_pending_finalize(&self) -> bool {
        matches!(
            &self.finalize,
            PendingFinalizeState::Buffered(pending) if pending.response.commits_upstream()
        )
    }

    pub(super) fn handle_text(
        &mut self,
        channel: usize,
        rewritten: Option<RewrittenSplitResponse>,
        passthrough_text: Option<String>,
        upstream_error: Option<(u16, String)>,
    ) -> Vec<CoordinatorAction> {
        let mut actions = Vec::new();

        if upstream_error.is_some() {
            self.flush_pending(&mut actions, FinalizeMode::NonTerminal);
        }

        if let Some(rewritten) = rewritten {
            if rewritten.had_finalize() {
                self.channels[channel].last_finalize_generation =
                    Some(self.current_finalize_generation);
            }

            let (immediate, finalize) = rewritten.split_mixed_finalize();
            if let Some(rewritten) = immediate {
                actions.push(CoordinatorAction::ForwardRewritten(rewritten));
            }

            if let Some(finalize_response) = finalize {
                self.handle_finalize_response(channel, finalize_response, &mut actions);
            }
        } else if let Some(text) = passthrough_text {
            actions.push(CoordinatorAction::ForwardText(text));
        }

        if let Some((code, reason)) = upstream_error {
            actions.push(CoordinatorAction::CloseDownstream {
                code,
                reason: reason.clone(),
            });
            actions.push(CoordinatorAction::ShutdownUpstreams(
                ShutdownSignal::Close { code, reason },
            ));
        }

        actions
    }

    pub(super) fn handle_upstream_closed(
        &mut self,
        channel: usize,
        code: u16,
        reason: String,
    ) -> Vec<CoordinatorAction> {
        self.channels[channel].phase = ChannelPhase::Closed;
        let mut actions = Vec::new();

        if code != 1000 {
            self.flush_pending(&mut actions, FinalizeMode::NonTerminal);
            actions.push(CoordinatorAction::CloseDownstream {
                code,
                reason: reason.clone(),
            });
            actions.push(CoordinatorAction::ShutdownUpstreams(
                ShutdownSignal::Close { code, reason },
            ));
            return actions;
        }

        if self.should_release_pending_terminal(channel) {
            self.release_pending_terminal(&mut actions);
        }

        if self.all_channels_closed() {
            actions.push(CoordinatorAction::CloseDownstream {
                code,
                reason: reason.clone(),
            });
            actions.push(CoordinatorAction::ShutdownUpstreams(
                ShutdownSignal::Close { code, reason },
            ));
        }

        actions
    }

    pub(super) fn handle_fatal(&mut self, signal: ShutdownSignal) -> Vec<CoordinatorAction> {
        let mut actions = Vec::new();
        match signal {
            ShutdownSignal::Close { code, reason } => {
                self.flush_pending(&mut actions, FinalizeMode::NonTerminal);
                actions.push(CoordinatorAction::CloseDownstream {
                    code,
                    reason: reason.clone(),
                });
                actions.push(CoordinatorAction::ShutdownUpstreams(
                    ShutdownSignal::Close { code, reason },
                ));
            }
            ShutdownSignal::Abort => {
                self.flush_pending(&mut actions, FinalizeMode::NonTerminal);
                actions.push(CoordinatorAction::AbortDownstream);
                actions.push(CoordinatorAction::ShutdownUpstreams(ShutdownSignal::Abort));
            }
            ShutdownSignal::Failover => {
                self.discard_pending();
                actions.push(CoordinatorAction::ShutdownUpstreams(
                    ShutdownSignal::Failover,
                ));
            }
        }
        actions
    }

    pub(super) fn handle_client_closed(
        &mut self,
        code: u16,
        reason: String,
    ) -> Vec<CoordinatorAction> {
        // The downstream reader has already observed EOF/error/Close, so queued
        // transcript frames can no longer be delivered to the client.
        self.discard_pending();
        vec![CoordinatorAction::ShutdownUpstreams(
            ShutdownSignal::Close { code, reason },
        )]
    }

    fn handle_finalize_response(
        &mut self,
        channel: usize,
        mut response: RewrittenSplitResponse,
        actions: &mut Vec<CoordinatorAction>,
    ) {
        let generation = self.current_finalize_generation;
        match std::mem::replace(&mut self.finalize, PendingFinalizeState::Empty) {
            PendingFinalizeState::Released {
                generation: released_generation,
            } if released_generation == generation => {
                response.apply_finalize_mode(FinalizeMode::NonTerminal);
                actions.push(CoordinatorAction::ForwardRewritten(response));
                self.finalize = PendingFinalizeState::Released {
                    generation: released_generation,
                };
            }
            PendingFinalizeState::Empty | PendingFinalizeState::Released { .. } => {
                self.finalize = PendingFinalizeState::Buffered(Box::new(PendingFinalize {
                    channel,
                    generation,
                    response,
                }));
            }
            PendingFinalizeState::Buffered(mut previous) => {
                previous
                    .response
                    .apply_finalize_mode(FinalizeMode::NonTerminal);
                actions.push(CoordinatorAction::ForwardRewritten(previous.response));
                self.finalize = PendingFinalizeState::Buffered(Box::new(PendingFinalize {
                    channel,
                    generation,
                    response,
                }));
            }
        }
    }

    fn should_release_pending_terminal(&self, closing_channel: usize) -> bool {
        let PendingFinalizeState::Buffered(pending) = &self.finalize else {
            return false;
        };

        self.all_channels_closed()
            || (pending.channel == closing_channel
                && self.channels[1 - closing_channel].last_finalize_generation
                    == Some(pending.generation))
    }

    fn release_pending_terminal(&mut self, actions: &mut Vec<CoordinatorAction>) {
        if matches!(self.finalize, PendingFinalizeState::Buffered(_))
            && let PendingFinalizeState::Buffered(mut pending) =
                std::mem::replace(&mut self.finalize, PendingFinalizeState::Empty)
        {
            pending.response.apply_finalize_mode(FinalizeMode::Terminal);
            actions.push(CoordinatorAction::ForwardRewritten(pending.response));
            self.finalize = PendingFinalizeState::Released {
                generation: pending.generation,
            };
        }
    }

    fn flush_pending(&mut self, actions: &mut Vec<CoordinatorAction>, mode: FinalizeMode) {
        if matches!(self.finalize, PendingFinalizeState::Buffered(_))
            && let PendingFinalizeState::Buffered(mut pending) =
                std::mem::replace(&mut self.finalize, PendingFinalizeState::Empty)
        {
            pending.response.apply_finalize_mode(mode);
            actions.push(CoordinatorAction::ForwardRewritten(pending.response));
        }
    }

    fn discard_pending(&mut self) {
        if matches!(self.finalize, PendingFinalizeState::Buffered(_)) {
            self.finalize = PendingFinalizeState::Empty;
        }
    }

    fn all_channels_closed(&self) -> bool {
        self.channels
            .iter()
            .all(|channel| channel.phase == ChannelPhase::Closed)
    }
}

#[cfg(test)]
mod tests {
    use super::super::payload::{FinalizeMode, rewrite_split_response};
    use super::*;

    fn rewritten(text: &str) -> RewrittenSplitResponse {
        rewrite_split_response(text, 0, 2, FinalizeMode::Preserve).unwrap()
    }

    fn rewritten_for_channel(text: &str, channel: i32) -> RewrittenSplitResponse {
        rewrite_split_response(text, channel, 2, FinalizeMode::Preserve).unwrap()
    }

    fn finalize_result(transcript: &str, channel: i32) -> RewrittenSplitResponse {
        let payload = serde_json::json!({
            "type": "Results",
            "channel_index": [0, 1],
            "duration": 0.0,
            "start": 0.0,
            "is_final": true,
            "speech_final": true,
            "from_finalize": true,
            "channel": {
                "alternatives": [{
                    "transcript": transcript,
                    "confidence": 1.0,
                    "words": []
                }]
            },
            "metadata": {
                "request_id": "",
                "model_info": { "name": "", "version": "", "arch": "" },
                "model_uuid": ""
            }
        })
        .to_string();
        rewritten_for_channel(&payload, channel)
    }

    fn assert_finalize_action(
        action: CoordinatorAction,
        expected_transcript: &str,
        expected_from_finalize: bool,
    ) {
        let CoordinatorAction::ForwardRewritten(rewritten) = action else {
            panic!("expected ForwardRewritten action");
        };
        let parsed: serde_json::Value =
            serde_json::from_str(&rewritten.into_text().unwrap()).unwrap();
        assert_eq!(
            parsed["from_finalize"],
            serde_json::json!(expected_from_finalize)
        );
        assert_eq!(
            parsed["channel"]["alternatives"][0]["transcript"],
            expected_transcript
        );
    }

    fn assert_close_downstream(action: CoordinatorAction, code: u16, reason: &str) {
        match action {
            CoordinatorAction::CloseDownstream {
                code: actual_code,
                reason: actual_reason,
            } => assert_eq!((actual_code, actual_reason.as_str()), (code, reason)),
            _ => panic!("expected downstream close"),
        }
    }

    fn assert_shutdown_close(action: CoordinatorAction, code: u16, reason: &str) {
        match action {
            CoordinatorAction::ShutdownUpstreams(ShutdownSignal::Close {
                code: actual_code,
                reason: actual_reason,
            }) => assert_eq!((actual_code, actual_reason.as_str()), (code, reason)),
            _ => panic!("expected upstream shutdown close"),
        }
    }

    #[test]
    fn keeps_replacing_pending_finalize_until_emitting_channel_closes() {
        let mut coordinator = SplitCoordinator::default();
        assert!(
            coordinator
                .handle_text(0, Some(finalize_result("first", 0)), None, None)
                .is_empty()
        );
        let close_actions = coordinator.handle_upstream_closed(1, 1000, "done".to_string());
        assert!(
            close_actions.is_empty(),
            "pending finalize should stay buffered while the emitting channel is still open"
        );

        let later_actions =
            coordinator.handle_text(0, Some(finalize_result("later", 0)), None, None);
        assert_eq!(later_actions.len(), 1);
        assert_finalize_action(later_actions.into_iter().next().unwrap(), "first", false);

        let terminal_actions = coordinator.handle_upstream_closed(0, 1000, "done".to_string());
        let mut iter = terminal_actions.into_iter();
        assert_finalize_action(iter.next().unwrap(), "later", true);
        assert_close_downstream(iter.next().unwrap(), 1000, "done");
        assert_shutdown_close(iter.next().unwrap(), 1000, "done");
    }

    #[test]
    fn sibling_normal_close_does_not_terminate_while_emitting_channel_has_trailing_speech() {
        let mut coordinator = SplitCoordinator::default();
        coordinator.handle_finalize_requested();
        assert!(
            coordinator
                .handle_text(0, Some(finalize_result("mic-done", 0)), None, None)
                .is_empty()
        );

        let spk_actions =
            coordinator.handle_text(1, Some(finalize_result("spk-first", 1)), None, None);
        assert_eq!(spk_actions.len(), 1);
        assert_finalize_action(spk_actions.into_iter().next().unwrap(), "mic-done", false);

        // Channel 0 closes cleanly while channel 1 (the emitting channel) is still open
        // and has trailing finalize-bearing speech.
        let mic_close = coordinator.handle_upstream_closed(0, 1000, "mic done".to_string());
        assert!(
            mic_close.is_empty(),
            "closing the non-emitting sibling must not release a terminal finalize while the emitting channel is still open"
        );

        let spk_trailing =
            coordinator.handle_text(1, Some(finalize_result("spk-second", 1)), None, None);
        assert_eq!(spk_trailing.len(), 1);
        assert_finalize_action(spk_trailing.into_iter().next().unwrap(), "spk-first", false);

        let spk_close = coordinator.handle_upstream_closed(1, 1000, "spk done".to_string());
        let mut iter = spk_close.into_iter();
        assert_finalize_action(iter.next().unwrap(), "spk-second", true);
        assert_close_downstream(iter.next().unwrap(), 1000, "spk done");
        assert_shutdown_close(iter.next().unwrap(), 1000, "spk done");
    }

    #[test]
    fn emitting_channel_close_releases_terminal_finalize_after_sibling_answered() {
        let mut coordinator = SplitCoordinator::default();
        coordinator.handle_finalize_requested();

        assert!(
            coordinator
                .handle_text(1, Some(finalize_result("spk-done", 1)), None, None)
                .is_empty()
        );

        let mic_actions =
            coordinator.handle_text(0, Some(finalize_result("mic-done", 0)), None, None);
        assert_eq!(mic_actions.len(), 1);
        assert_finalize_action(mic_actions.into_iter().next().unwrap(), "spk-done", false);

        // Mic closes cleanly after speaker already answered the same finalize generation,
        // while speaker remains open.
        let mic_close = coordinator.handle_upstream_closed(0, 1000, "mic done".to_string());
        assert_eq!(mic_close.len(), 1);
        assert_finalize_action(mic_close.into_iter().next().unwrap(), "mic-done", true);

        // Any late finalize from the still-open speaker in the same generation stays non-terminal.
        let late_same_gen =
            coordinator.handle_text(1, Some(finalize_result("spk-late", 1)), None, None);
        assert_eq!(late_same_gen.len(), 1);
        assert_finalize_action(late_same_gen.into_iter().next().unwrap(), "spk-late", false);

        // A subsequent finalize generation can still emit its own terminal finalize when speaker closes.
        coordinator.handle_finalize_requested();
        assert!(
            coordinator
                .handle_text(1, Some(finalize_result("spk-next", 1)), None, None)
                .is_empty()
        );

        let spk_close = coordinator.handle_upstream_closed(1, 1000, "spk done".to_string());
        assert_eq!(spk_close.len(), 3);
        let mut iter = spk_close.into_iter();
        assert_finalize_action(iter.next().unwrap(), "spk-next", true);
        assert_close_downstream(iter.next().unwrap(), 1000, "spk done");
        assert_shutdown_close(iter.next().unwrap(), 1000, "spk done");
    }

    #[test]
    fn emitting_channel_close_does_not_release_when_sibling_answered_older_generation() {
        let mut coordinator = SplitCoordinator::default();
        coordinator.handle_finalize_requested();
        assert!(
            coordinator
                .handle_text(1, Some(finalize_result("spk-gen1", 1)), None, None)
                .is_empty()
        );

        coordinator.handle_finalize_requested();
        let mic_actions =
            coordinator.handle_text(0, Some(finalize_result("mic-gen2", 0)), None, None);
        assert_eq!(mic_actions.len(), 1);
        assert_finalize_action(mic_actions.into_iter().next().unwrap(), "spk-gen1", false);

        let mic_close = coordinator.handle_upstream_closed(0, 1000, "mic done".to_string());
        assert!(
            mic_close.is_empty(),
            "buffered gen-2 finalize must not release while open sibling only answered gen-1"
        );

        let spk_close = coordinator.handle_upstream_closed(1, 1000, "spk done".to_string());
        assert_eq!(spk_close.len(), 3);
        let mut iter = spk_close.into_iter();
        assert_finalize_action(iter.next().unwrap(), "mic-gen2", true);
        assert_close_downstream(iter.next().unwrap(), 1000, "spk done");
        assert_shutdown_close(iter.next().unwrap(), 1000, "spk done");
    }

    #[test]
    fn mixed_finalize_batch_forwards_non_final_updates_immediately() {
        let mixed = rewritten(
            r#"[{"type":"Results","channel_index":[0,1],"duration":0.0,"start":0.0,"is_final":true,"speech_final":true,"from_finalize":true,"channel":{"alternatives":[{"transcript":"done","confidence":1.0,"words":[]}]},"metadata":{"request_id":"","model_info":{"name":"","version":"","arch":""},"model_uuid":""}},{"type":"Results","channel_index":[0,1],"duration":0.0,"start":1.0,"is_final":false,"speech_final":false,"from_finalize":false,"channel":{"alternatives":[{"transcript":"live","confidence":1.0,"words":[]}]},"metadata":{"request_id":"","model_info":{"name":"","version":"","arch":""},"model_uuid":""}}]"#,
        );

        let mut coordinator = SplitCoordinator::default();
        let actions = coordinator.handle_text(0, Some(mixed), None, None);
        assert_eq!(actions.len(), 1);
        assert_finalize_action(actions.into_iter().next().unwrap(), "live", false);

        let actions = coordinator.handle_upstream_closed(1, 1000, "done".to_string());
        assert!(actions.is_empty());

        let actions = coordinator.handle_upstream_closed(0, 1000, "done".to_string());
        let mut iter = actions.into_iter();
        assert_finalize_action(iter.next().unwrap(), "done", true);
        assert_close_downstream(iter.next().unwrap(), 1000, "done");
        assert_shutdown_close(iter.next().unwrap(), 1000, "done");
    }

    #[test]
    fn task_completion_closes_release_terminal_finalize_without_socket_close() {
        let mut coordinator = SplitCoordinator::default();

        assert!(
            coordinator
                .handle_text(0, Some(finalize_result("", 0)), None, None)
                .is_empty()
        );
        let actions = coordinator.handle_upstream_closed(0, 1000, "upstream_task_finished".into());
        assert!(actions.is_empty());

        let actions = coordinator.handle_text(1, Some(finalize_result("", 1)), None, None);
        assert_eq!(actions.len(), 1);
        assert_finalize_action(actions.into_iter().next().unwrap(), "", false);

        let actions = coordinator.handle_upstream_closed(1, 1000, "upstream_task_finished".into());
        assert_eq!(actions.len(), 3);
        let mut iter = actions.into_iter();
        assert_finalize_action(iter.next().unwrap(), "", true);
        assert_close_downstream(iter.next().unwrap(), 1000, "upstream_task_finished");
        assert_shutdown_close(iter.next().unwrap(), 1000, "upstream_task_finished");

        // Any hypothetical late finalize after terminal release stays non-terminal.
        let late = coordinator.handle_text(0, Some(finalize_result("late", 0)), None, None);
        assert_eq!(late.len(), 1);
        assert_finalize_action(late.into_iter().next().unwrap(), "late", false);
    }

    #[test]
    fn client_close_discards_pending_finalize_and_shuts_down_upstreams() {
        let mut coordinator = SplitCoordinator::default();
        assert!(
            coordinator
                .handle_text(0, Some(finalize_result("buffered-mic", 0)), None, None)
                .is_empty()
        );
        assert!(coordinator.has_committing_pending_finalize());

        let actions = coordinator.handle_client_closed(1000, "client_closed".to_string());
        assert!(!coordinator.has_committing_pending_finalize());
        assert_eq!(actions.len(), 1);
        assert_shutdown_close(actions.into_iter().next().unwrap(), 1000, "client_closed");
    }

    #[test]
    fn flushes_buffered_finalize_when_sibling_closes_last() {
        let mut coordinator = SplitCoordinator::default();
        assert!(
            coordinator
                .handle_text(0, Some(finalize_result("last-utterance", 0)), None, None)
                .is_empty()
        );

        let actions = coordinator.handle_upstream_closed(0, 1000, "done".to_string());
        assert!(
            actions.is_empty(),
            "pending finalize should stay buffered until the sibling also closes"
        );

        let actions = coordinator.handle_upstream_closed(1, 1000, "done".to_string());
        let mut iter = actions.into_iter();
        assert_finalize_action(iter.next().unwrap(), "last-utterance", true);
        assert_close_downstream(iter.next().unwrap(), 1000, "done");
        assert_shutdown_close(iter.next().unwrap(), 1000, "done");
    }

    #[test]
    fn non_normal_upstream_close_flushes_pending_and_closes_downstream() {
        let mut coordinator = SplitCoordinator::default();
        assert!(
            coordinator
                .handle_text(0, Some(finalize_result("first", 0)), None, None)
                .is_empty()
        );

        let actions = coordinator.handle_upstream_closed(1, 1011, "speaker_failed".to_string());
        assert_eq!(actions.len(), 3);
        let mut actions = actions.into_iter();

        assert_finalize_action(actions.next().unwrap(), "first", false);
        assert_close_downstream(actions.next().unwrap(), 1011, "speaker_failed");
        assert_shutdown_close(actions.next().unwrap(), 1011, "speaker_failed");
    }

    #[test]
    fn fatal_close_flushes_pending_and_preserves_structured_error_for_downstream() {
        let mut coordinator = SplitCoordinator::default();
        assert!(
            coordinator
                .handle_text(0, Some(finalize_result("first", 0)), None, None)
                .is_empty()
        );

        let actions = coordinator.handle_fatal(ShutdownSignal::Close {
            code: 1011,
            reason: "upstream_disconnected".to_string(),
        });
        assert_eq!(actions.len(), 3);
        let mut actions = actions.into_iter();

        assert_finalize_action(actions.next().unwrap(), "first", false);
        assert_close_downstream(actions.next().unwrap(), 1011, "upstream_disconnected");
        assert_shutdown_close(actions.next().unwrap(), 1011, "upstream_disconnected");
    }

    #[test]
    fn fatal_failover_discards_pending_without_leaking_attempt1_frame() {
        let mut coordinator = SplitCoordinator::default();
        assert!(
            coordinator
                .handle_text(0, Some(finalize_result("attempt1-buffered", 0)), None, None)
                .is_empty()
        );

        let actions = coordinator.handle_fatal(ShutdownSignal::Failover);
        assert_eq!(actions.len(), 1);
        assert!(matches!(
            actions.into_iter().next().unwrap(),
            CoordinatorAction::ShutdownUpstreams(ShutdownSignal::Failover)
        ));
    }

    #[test]
    fn fatal_abort_still_aborts_when_no_structured_close_exists() {
        let actions = SplitCoordinator::default().handle_fatal(ShutdownSignal::Abort);
        assert_eq!(actions.len(), 2);
        let mut actions = actions.into_iter();

        assert!(matches!(
            actions.next().unwrap(),
            CoordinatorAction::AbortDownstream
        ));
        assert!(matches!(
            actions.next().unwrap(),
            CoordinatorAction::ShutdownUpstreams(ShutdownSignal::Abort)
        ));
    }
}
