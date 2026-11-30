use std::collections::VecDeque;
use std::num::NonZeroU64;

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
enum ChannelFinalizeStatus {
    Pending,
    Finalized,
}

struct BufferedFinalize {
    channel: usize,
    response: RewrittenSplitResponse,
}

struct RequestedFinalizeCycle {
    #[allow(dead_code)]
    generation: NonZeroU64,
    channels: [ChannelFinalizeStatus; 2],
    pending: Option<BufferedFinalize>,
}

impl RequestedFinalizeCycle {
    fn new(generation: NonZeroU64) -> Self {
        Self {
            generation,
            channels: [ChannelFinalizeStatus::Pending; 2],
            pending: None,
        }
    }

    fn is_channel_done(&self, channel: usize, channel_phases: &[ChannelPhase; 2]) -> bool {
        self.channels[channel] == ChannelFinalizeStatus::Finalized
            || channel_phases[channel] == ChannelPhase::Closed
    }

    fn is_complete(&self, channel_phases: &[ChannelPhase; 2]) -> bool {
        self.is_channel_done(0, channel_phases) && self.is_channel_done(1, channel_phases)
    }
}

enum UnsolicitedFinalizeState {
    Idle,
    Pending {
        channels: [ChannelFinalizeStatus; 2],
        buffered: Box<BufferedFinalize>,
    },
    Completed,
}

enum FinalizeState {
    Unsolicited(UnsolicitedFinalizeState),
    Requested {
        next_generation: NonZeroU64,
        active_cycles: VecDeque<RequestedFinalizeCycle>,
    },
}

pub(super) struct SplitCoordinator {
    channels: [ChannelPhase; 2],
    finalize: FinalizeState,
}

impl Default for SplitCoordinator {
    fn default() -> Self {
        Self {
            channels: [ChannelPhase::Open; 2],
            finalize: FinalizeState::Unsolicited(UnsolicitedFinalizeState::Idle),
        }
    }
}

impl SplitCoordinator {
    pub(super) fn handle_finalize_requested(&mut self) -> Vec<CoordinatorAction> {
        let mut actions = Vec::new();
        if self.all_channels_closed() {
            return actions;
        }

        match &mut self.finalize {
            FinalizeState::Unsolicited(unsolicited) => {
                if let UnsolicitedFinalizeState::Pending { buffered, .. } =
                    std::mem::replace(unsolicited, UnsolicitedFinalizeState::Completed)
                {
                    let mut response = buffered.response;
                    response.apply_finalize_mode(FinalizeMode::NonTerminal);
                    actions.push(CoordinatorAction::ForwardRewritten(response));
                }
                let mut active_cycles = VecDeque::new();
                active_cycles.push_back(RequestedFinalizeCycle::new(NonZeroU64::MIN));
                self.finalize = FinalizeState::Requested {
                    next_generation: NonZeroU64::MIN.saturating_add(1),
                    active_cycles,
                };
            }
            FinalizeState::Requested {
                next_generation,
                active_cycles,
            } => {
                let generation = *next_generation;
                *next_generation = next_generation.saturating_add(1);
                active_cycles.push_back(RequestedFinalizeCycle::new(generation));
            }
        }

        actions
    }

    pub(super) fn has_committing_pending_finalize(&self) -> bool {
        match &self.finalize {
            FinalizeState::Unsolicited(UnsolicitedFinalizeState::Pending { buffered, .. }) => {
                buffered.response.commits_upstream()
            }
            FinalizeState::Unsolicited(_) => false,
            FinalizeState::Requested { active_cycles, .. } => active_cycles.iter().any(|cycle| {
                cycle
                    .pending
                    .as_ref()
                    .is_some_and(|buffered| buffered.response.commits_upstream())
            }),
        }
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
            self.flush_all_pending(&mut actions, FinalizeMode::NonTerminal);
        }

        if let Some(rewritten) = rewritten {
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
        self.channels[channel] = ChannelPhase::Closed;
        let mut actions = Vec::new();

        if code != 1000 {
            self.flush_all_pending(&mut actions, FinalizeMode::NonTerminal);
            actions.push(CoordinatorAction::CloseDownstream {
                code,
                reason: reason.clone(),
            });
            actions.push(CoordinatorAction::ShutdownUpstreams(
                ShutdownSignal::Close { code, reason },
            ));
            return actions;
        }

        self.release_completed_on_normal_close(channel, &mut actions);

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
                self.flush_all_pending(&mut actions, FinalizeMode::NonTerminal);
                actions.push(CoordinatorAction::CloseDownstream {
                    code,
                    reason: reason.clone(),
                });
                actions.push(CoordinatorAction::ShutdownUpstreams(
                    ShutdownSignal::Close { code, reason },
                ));
            }
            ShutdownSignal::Abort => {
                self.flush_all_pending(&mut actions, FinalizeMode::NonTerminal);
                actions.push(CoordinatorAction::AbortDownstream);
                actions.push(CoordinatorAction::ShutdownUpstreams(ShutdownSignal::Abort));
            }
            ShutdownSignal::Failover => {
                self.discard_all_pending();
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
        let mut actions = Vec::new();
        self.flush_all_pending(&mut actions, FinalizeMode::NonTerminal);
        actions.push(CoordinatorAction::ShutdownUpstreams(
            ShutdownSignal::Close { code, reason },
        ));
        actions
    }

    fn handle_finalize_response(
        &mut self,
        channel: usize,
        mut response: RewrittenSplitResponse,
        actions: &mut Vec<CoordinatorAction>,
    ) {
        match &mut self.finalize {
            FinalizeState::Requested { active_cycles, .. } => {
                let Some(idx) = active_cycles
                    .iter()
                    .position(|cycle| cycle.channels[channel] == ChannelFinalizeStatus::Pending)
                else {
                    response.apply_finalize_mode(FinalizeMode::NonTerminal);
                    actions.push(CoordinatorAction::ForwardRewritten(response));
                    return;
                };

                active_cycles[idx].channels[channel] = ChannelFinalizeStatus::Finalized;

                if active_cycles[idx].is_complete(&self.channels) {
                    if let Some(mut buffered) = active_cycles[idx].pending.take() {
                        buffered
                            .response
                            .apply_finalize_mode(FinalizeMode::NonTerminal);
                        actions.push(CoordinatorAction::ForwardRewritten(buffered.response));
                    }
                    response.apply_finalize_mode(FinalizeMode::Terminal);
                    actions.push(CoordinatorAction::ForwardRewritten(response));
                    active_cycles.remove(idx);
                } else if let Some(mut replaced) = active_cycles[idx]
                    .pending
                    .replace(BufferedFinalize { channel, response })
                {
                    replaced
                        .response
                        .apply_finalize_mode(FinalizeMode::NonTerminal);
                    actions.push(CoordinatorAction::ForwardRewritten(replaced.response));
                }
            }
            FinalizeState::Unsolicited(unsolicited) => {
                match std::mem::replace(unsolicited, UnsolicitedFinalizeState::Completed) {
                    UnsolicitedFinalizeState::Idle => {
                        let mut channels = [ChannelFinalizeStatus::Pending; 2];
                        channels[channel] = ChannelFinalizeStatus::Finalized;
                        *unsolicited = UnsolicitedFinalizeState::Pending {
                            channels,
                            buffered: Box::new(BufferedFinalize { channel, response }),
                        };
                    }
                    UnsolicitedFinalizeState::Pending {
                        mut channels,
                        mut buffered,
                    } => {
                        channels[channel] = ChannelFinalizeStatus::Finalized;
                        if channels == [ChannelFinalizeStatus::Finalized; 2] {
                            buffered
                                .response
                                .apply_finalize_mode(FinalizeMode::NonTerminal);
                            actions.push(CoordinatorAction::ForwardRewritten(buffered.response));
                            response.apply_finalize_mode(FinalizeMode::Terminal);
                            actions.push(CoordinatorAction::ForwardRewritten(response));
                            *unsolicited = UnsolicitedFinalizeState::Completed;
                        } else {
                            buffered
                                .response
                                .apply_finalize_mode(FinalizeMode::NonTerminal);
                            actions.push(CoordinatorAction::ForwardRewritten(buffered.response));
                            *unsolicited = UnsolicitedFinalizeState::Pending {
                                channels,
                                buffered: Box::new(BufferedFinalize { channel, response }),
                            };
                        }
                    }
                    UnsolicitedFinalizeState::Completed => {
                        response.apply_finalize_mode(FinalizeMode::NonTerminal);
                        actions.push(CoordinatorAction::ForwardRewritten(response));
                        *unsolicited = UnsolicitedFinalizeState::Completed;
                    }
                }
            }
        }
    }

    fn release_completed_on_normal_close(
        &mut self,
        channel: usize,
        actions: &mut Vec<CoordinatorAction>,
    ) {
        let all_closed = self.all_channels_closed();
        match &mut self.finalize {
            FinalizeState::Requested { active_cycles, .. } => {
                let mut remaining = VecDeque::with_capacity(active_cycles.len());
                while let Some(mut cycle) = active_cycles.pop_front() {
                    if cycle.is_complete(&self.channels) {
                        if let Some(mut buffered) = cycle.pending.take() {
                            buffered
                                .response
                                .apply_finalize_mode(FinalizeMode::Terminal);
                            actions.push(CoordinatorAction::ForwardRewritten(buffered.response));
                        }
                    } else {
                        remaining.push_back(cycle);
                    }
                }
                *active_cycles = remaining;
            }
            FinalizeState::Unsolicited(unsolicited) => {
                let should_release = match unsolicited {
                    UnsolicitedFinalizeState::Pending { channels, buffered } => {
                        all_closed
                            || (buffered.channel == channel
                                && (self.channels[1 - channel] == ChannelPhase::Closed
                                    || channels[1 - channel] == ChannelFinalizeStatus::Finalized))
                    }
                    UnsolicitedFinalizeState::Idle | UnsolicitedFinalizeState::Completed => false,
                };
                if should_release
                    && let UnsolicitedFinalizeState::Pending { mut buffered, .. } =
                        std::mem::replace(unsolicited, UnsolicitedFinalizeState::Completed)
                {
                    buffered
                        .response
                        .apply_finalize_mode(FinalizeMode::Terminal);
                    actions.push(CoordinatorAction::ForwardRewritten(buffered.response));
                }
            }
        }
    }

    fn flush_all_pending(&mut self, actions: &mut Vec<CoordinatorAction>, mode: FinalizeMode) {
        match &mut self.finalize {
            FinalizeState::Unsolicited(unsolicited) => {
                if let UnsolicitedFinalizeState::Pending { mut buffered, .. } =
                    std::mem::replace(unsolicited, UnsolicitedFinalizeState::Completed)
                {
                    buffered.response.apply_finalize_mode(mode);
                    actions.push(CoordinatorAction::ForwardRewritten(buffered.response));
                }
            }
            FinalizeState::Requested { active_cycles, .. } => {
                for cycle in active_cycles.iter_mut() {
                    if let Some(mut buffered) = cycle.pending.take() {
                        buffered.response.apply_finalize_mode(mode);
                        actions.push(CoordinatorAction::ForwardRewritten(buffered.response));
                    }
                }
                active_cycles.clear();
            }
        }
    }

    fn discard_all_pending(&mut self) {
        match &mut self.finalize {
            FinalizeState::Unsolicited(unsolicited) => {
                if matches!(unsolicited, UnsolicitedFinalizeState::Pending { .. }) {
                    *unsolicited = UnsolicitedFinalizeState::Completed;
                }
            }
            FinalizeState::Requested { active_cycles, .. } => {
                active_cycles.clear();
            }
        }
    }

    fn all_channels_closed(&self) -> bool {
        self.channels
            .iter()
            .all(|phase| *phase == ChannelPhase::Closed)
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
            !close_actions
                .iter()
                .any(|action| matches!(action, CoordinatorAction::ForwardRewritten(_))),
            "pending unsolicited finalize should stay buffered while the emitting channel is still open"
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
    fn mixed_finalize_batch_forwards_non_final_updates_immediately() {
        let mixed = rewritten(
            r#"[{"type":"Results","channel_index":[0,1],"duration":0.0,"start":0.0,"is_final":true,"speech_final":true,"from_finalize":true,"channel":{"alternatives":[{"transcript":"done","confidence":1.0,"words":[]}]},"metadata":{"request_id":"","model_info":{"name":"","version":"","arch":""},"model_uuid":""}},{"type":"Results","channel_index":[0,1],"duration":0.0,"start":1.0,"is_final":false,"speech_final":false,"from_finalize":false,"channel":{"alternatives":[{"transcript":"live","confidence":1.0,"words":[]}]},"metadata":{"request_id":"","model_info":{"name":"","version":"","arch":""},"model_uuid":""}}]"#,
        );

        let mut coordinator = SplitCoordinator::default();
        let actions = coordinator.handle_text(0, Some(mixed), None, None);
        assert_eq!(actions.len(), 1);
        assert_finalize_action(actions.into_iter().next().unwrap(), "live", false);

        let actions = coordinator.handle_upstream_closed(1, 1000, "done".to_string());
        assert!(
            !actions
                .iter()
                .any(|action| matches!(action, CoordinatorAction::ForwardRewritten(_)))
        );

        let actions = coordinator.handle_upstream_closed(0, 1000, "done".to_string());
        let mut iter = actions.into_iter();
        assert_finalize_action(iter.next().unwrap(), "done", true);
        assert_close_downstream(iter.next().unwrap(), 1000, "done");
        assert_shutdown_close(iter.next().unwrap(), 1000, "done");
    }

    #[test]
    fn keep_open_split_channels_emit_terminal_finalize_on_text_without_closing() {
        let mut coordinator = SplitCoordinator::default();
        assert!(coordinator.handle_finalize_requested().is_empty());

        assert!(
            coordinator
                .handle_text(0, Some(finalize_result("mic-done", 0)), None, None)
                .is_empty()
        );

        let actions = coordinator.handle_text(1, Some(finalize_result("spk-done", 1)), None, None);
        assert_eq!(actions.len(), 2);
        let mut iter = actions.into_iter();
        assert_finalize_action(iter.next().unwrap(), "mic-done", false);
        assert_finalize_action(iter.next().unwrap(), "spk-done", true);

        // Subsequent finalize request on the same keep-open sockets gets a fresh terminal finalize.
        assert!(coordinator.handle_finalize_requested().is_empty());
        assert!(
            coordinator
                .handle_text(1, Some(finalize_result("spk-next", 1)), None, None)
                .is_empty()
        );
        let actions = coordinator.handle_text(0, Some(finalize_result("mic-next", 0)), None, None);
        assert_eq!(actions.len(), 2);
        let mut iter = actions.into_iter();
        assert_finalize_action(iter.next().unwrap(), "spk-next", false);
        assert_finalize_action(iter.next().unwrap(), "mic-next", true);
    }

    #[test]
    fn task_completion_closes_release_terminal_finalize_without_duplicate() {
        let mut coordinator = SplitCoordinator::default();
        assert!(coordinator.handle_finalize_requested().is_empty());

        assert!(
            coordinator
                .handle_text(0, Some(finalize_result("", 0)), None, None)
                .is_empty()
        );
        let actions = coordinator.handle_upstream_closed(0, 1000, "upstream_task_finished".into());
        assert!(actions.is_empty());

        let actions = coordinator.handle_text(1, Some(finalize_result("", 1)), None, None);
        assert_eq!(actions.len(), 2);
        let mut iter = actions.into_iter();
        assert_finalize_action(iter.next().unwrap(), "", false);
        assert_finalize_action(iter.next().unwrap(), "", true);

        let actions = coordinator.handle_upstream_closed(1, 1000, "upstream_task_finished".into());
        assert_eq!(actions.len(), 2);
        let mut iter = actions.into_iter();
        assert_close_downstream(iter.next().unwrap(), 1000, "upstream_task_finished");
        assert_shutdown_close(iter.next().unwrap(), 1000, "upstream_task_finished");
    }

    #[test]
    fn overlapping_finalize_requests_attribute_responses_per_generation() {
        let mut coordinator = SplitCoordinator::default();
        assert!(coordinator.handle_finalize_requested().is_empty());

        // Channel 0 completes generation 1.
        assert!(
            coordinator
                .handle_text(0, Some(finalize_result("mic-1", 0)), None, None)
                .is_empty()
        );

        // Client sends generation 2 before channel 1 answers generation 1.
        assert!(coordinator.handle_finalize_requested().is_empty());

        // Channel 0 answers generation 2 before channel 1 answers generation 1.
        assert!(
            coordinator
                .handle_text(0, Some(finalize_result("mic-2", 0)), None, None)
                .is_empty()
        );

        // Channel 1's first finalize belongs to generation 1 (not generation 2).
        let gen1_actions =
            coordinator.handle_text(1, Some(finalize_result("spk-1", 1)), None, None);
        assert_eq!(gen1_actions.len(), 2);
        let mut iter = gen1_actions.into_iter();
        assert_finalize_action(iter.next().unwrap(), "mic-1", false);
        assert_finalize_action(iter.next().unwrap(), "spk-1", true);

        // Channel 1's second finalize completes generation 2.
        let gen2_actions =
            coordinator.handle_text(1, Some(finalize_result("spk-2", 1)), None, None);
        assert_eq!(gen2_actions.len(), 2);
        let mut iter = gen2_actions.into_iter();
        assert_finalize_action(iter.next().unwrap(), "mic-2", false);
        assert_finalize_action(iter.next().unwrap(), "spk-2", true);
    }

    #[test]
    fn unsolicited_finalize_does_not_emit_duplicate_gen0_terminal_finalize() {
        let mut coordinator = SplitCoordinator::default();
        assert!(
            coordinator
                .handle_text(0, Some(finalize_result("first", 0)), None, None)
                .is_empty()
        );

        let actions = coordinator.handle_text(1, Some(finalize_result("second", 1)), None, None);
        assert_eq!(actions.len(), 2);
        let mut iter = actions.into_iter();
        assert_finalize_action(iter.next().unwrap(), "first", false);
        assert_finalize_action(iter.next().unwrap(), "second", true);

        // Later unsolicited finalize after completion is downgraded immediately, not re-buffered.
        let later = coordinator.handle_text(0, Some(finalize_result("later", 0)), None, None);
        assert_eq!(later.len(), 1);
        assert_finalize_action(later.into_iter().next().unwrap(), "later", false);

        assert!(
            coordinator
                .handle_upstream_closed(1, 1000, "done".to_string())
                .is_empty()
        );
        let close_actions = coordinator.handle_upstream_closed(0, 1000, "done".to_string());
        assert!(
            !close_actions
                .iter()
                .any(|action| matches!(action, CoordinatorAction::ForwardRewritten(_))),
            "closing after completed unsolicited finalize must not emit a duplicate terminal finalize"
        );
    }

    #[test]
    fn client_close_flushes_pending_finalize_before_shutting_down_upstreams() {
        let mut coordinator = SplitCoordinator::default();
        assert!(coordinator.handle_finalize_requested().is_empty());
        assert!(
            coordinator
                .handle_text(0, Some(finalize_result("buffered-mic", 0)), None, None)
                .is_empty()
        );

        let actions = coordinator.handle_client_closed(1000, "client_closed".to_string());
        assert_eq!(actions.len(), 2);
        let mut iter = actions.into_iter();
        assert_finalize_action(iter.next().unwrap(), "buffered-mic", false);
        assert_shutdown_close(iter.next().unwrap(), 1000, "client_closed");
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
            !actions
                .iter()
                .any(|action| matches!(action, CoordinatorAction::ForwardRewritten(_))),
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
