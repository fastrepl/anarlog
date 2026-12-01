//! Shipping's `DictationController` (`dictation/controller.ts`) as a synchronous state
//! machine. Each input returns the work the host must start; the host reports completion back
//! (`started`, `released`, `finished`), so press/release/cancel ordering stays testable without
//! audio, providers or windows.

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Phase {
    #[default]
    Idle,
    Starting,
    Recording,
    Transcribing,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Effect {
    /// Check permissions, capture the focused field and open the microphone.
    Start,
    /// Stop the recording, transcribe it and insert the text.
    Finish,
    /// Release the microphone without transcribing.
    Cancel,
}

/// Recordings end on their own after five minutes, like shipping's `setTimeout`.
pub const MAX_RECORDING: std::time::Duration = std::time::Duration::from_secs(300);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum State {
    #[default]
    Idle,
    Starting {
        hands_free: bool,
        released: bool,
        cancelled: bool,
    },
    Recording {
        hands_free: bool,
        recording: u64,
    },
    Releasing,
    Transcribing {
        cancelled: bool,
    },
}

#[derive(Debug, Default)]
pub struct Controller {
    state: State,
    hands_free: bool,
    /// Identifies the current recording so a stale five-minute timer cannot finish a newer one.
    recording: u64,
}

impl Controller {
    pub fn new(hands_free: bool) -> Self {
        Self {
            hands_free,
            ..Self::default()
        }
    }

    /// Applies the hands-free setting to the next run; an active recording keeps the stop rule it
    /// started with.
    pub fn set_hands_free(&mut self, hands_free: bool) {
        self.hands_free = hands_free;
    }

    pub fn phase(&self) -> Phase {
        match self.state {
            State::Idle => Phase::Idle,
            State::Starting { .. } | State::Releasing => Phase::Starting,
            State::Recording { .. } => Phase::Recording,
            State::Transcribing { .. } => Phase::Transcribing,
        }
    }

    /// Whether the active run was cancelled; late results and errors are then dropped.
    pub fn cancelled(&self) -> bool {
        match self.state {
            State::Idle | State::Recording { .. } => false,
            State::Starting { cancelled, .. } | State::Transcribing { cancelled } => cancelled,
            State::Releasing => true,
        }
    }

    pub fn is_releasing(&self) -> bool {
        matches!(self.state, State::Releasing)
    }

    pub fn recording(&self) -> u64 {
        self.recording
    }

    pub fn press(&mut self) -> Option<Effect> {
        match self.state {
            State::Idle => {
                self.state = State::Starting {
                    hands_free: self.hands_free,
                    released: false,
                    cancelled: false,
                };
                Some(Effect::Start)
            }
            State::Starting {
                hands_free: true,
                cancelled: false,
                ..
            }
            | State::Recording {
                hands_free: true, ..
            } => self.release(true),
            _ => None,
        }
    }

    /// A press of a shortcut bound to one mode. A new run uses that mode; a running hands-free
    /// dictation finishes on any dictation key, and a hold-to-talk one ignores it.
    pub fn press_as(&mut self, hands_free: bool) -> Option<Effect> {
        let default = std::mem::replace(&mut self.hands_free, hands_free);
        let effect = self.press();
        self.hands_free = default;
        effect
    }

    /// The shortcut's release. Hands-free dictation ignores it; `force` is the second press,
    /// the panel's Done button or the time limit.
    pub fn release(&mut self, force: bool) -> Option<Effect> {
        match &mut self.state {
            State::Starting {
                hands_free,
                released,
                ..
            } => {
                if *hands_free && !force {
                    return None;
                }
                *released = true;
                None
            }
            State::Recording { hands_free, .. } => {
                if *hands_free && !force {
                    return None;
                }
                self.state = State::Transcribing { cancelled: false };
                Some(Effect::Finish)
            }
            State::Idle | State::Releasing | State::Transcribing { .. } => None,
        }
    }

    /// The five-minute limit for `recording`.
    pub fn timeout(&mut self, recording: u64) -> Option<Effect> {
        match self.state {
            State::Recording {
                recording: current, ..
            } if current == recording => self.release(true),
            _ => None,
        }
    }

    pub fn cancel(&mut self) -> Option<Effect> {
        match &mut self.state {
            State::Idle | State::Releasing => None,
            State::Starting { cancelled, .. } | State::Transcribing { cancelled } => {
                *cancelled = true;
                None
            }
            State::Recording { .. } => {
                // Stay busy until this recording has relinquished the microphone.
                self.state = State::Releasing;
                Some(Effect::Cancel)
            }
        }
    }

    /// Resets the controller to `Idle` immediately when the host tears down an active run
    /// (for example on suspension, disarm, or shortcut reconfiguration).
    pub fn reset(&mut self) {
        self.state = State::Idle;
    }

    /// The start work finished; `ok` means the microphone is now recording.
    pub fn started(&mut self, ok: bool) -> Option<Effect> {
        let State::Starting {
            hands_free,
            released,
            cancelled,
        } = self.state
        else {
            return None;
        };
        if !ok {
            // A rejected start never owns the recorder (chat may already be using it).
            self.state = State::Idle;
            return None;
        }
        if cancelled {
            self.state = State::Releasing;
            return Some(Effect::Cancel);
        }
        self.recording += 1;
        if released {
            self.state = State::Transcribing { cancelled: false };
            return Some(Effect::Finish);
        }
        self.state = State::Recording {
            hands_free,
            recording: self.recording,
        };
        None
    }

    /// The microphone was released after `Effect::Cancel`.
    pub fn released(&mut self) {
        if matches!(self.state, State::Releasing) {
            self.state = State::Idle;
        }
    }

    /// The finish work ended, inserted or not.
    pub fn finished(&mut self) {
        if matches!(self.state, State::Transcribing { .. }) {
            self.state = State::Idle;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hold_to_talk_records_until_release_and_finishes_once() {
        let mut controller = Controller::new(false);
        assert_eq!(controller.press(), Some(Effect::Start));
        assert_eq!(controller.press(), None);
        assert_eq!(controller.started(true), None);
        assert_eq!(controller.phase(), Phase::Recording);
        assert_eq!(controller.release(false), Some(Effect::Finish));
        assert_eq!(controller.phase(), Phase::Transcribing);
        assert_eq!(controller.release(false), None);
        controller.finished();
        assert_eq!(controller.phase(), Phase::Idle);
    }

    #[test]
    fn releasing_while_the_microphone_opens_finishes_as_soon_as_it_records() {
        let mut controller = Controller::new(false);
        controller.press();
        assert_eq!(controller.release(false), None);
        assert_eq!(controller.started(true), Some(Effect::Finish));
        assert_eq!(controller.phase(), Phase::Transcribing);
    }

    #[test]
    fn hands_free_ignores_release_and_finishes_on_the_second_press() {
        let mut controller = Controller::new(true);
        controller.press();
        controller.started(true);
        assert_eq!(controller.release(false), None);
        assert_eq!(controller.press(), Some(Effect::Finish));
        // Pressing while transcribing does nothing; the next dictation starts after it ends.
        assert_eq!(controller.press(), None);
        controller.finished();
        assert_eq!(controller.press(), Some(Effect::Start));
    }

    #[test]
    fn hold_and_hands_free_shortcuts_armed_together_keep_each_runs_own_mode() {
        let mut controller = Controller::new(false);
        assert_eq!(controller.press_as(true), Some(Effect::Start));
        controller.started(true);
        // A hands-free run ignores releases, and a hold key also finishes it.
        assert_eq!(controller.release(false), None);
        assert_eq!(controller.press_as(false), Some(Effect::Finish));
        controller.finished();
        // The default mode is untouched: a hold run started by the main shortcut.
        assert_eq!(controller.press(), Some(Effect::Start));
        controller.started(true);
        assert_eq!(controller.press_as(true), None);
        assert_eq!(controller.release(false), Some(Effect::Finish));
    }

    #[test]
    fn cancel_releases_the_microphone_before_returning_to_idle() {
        let mut controller = Controller::new(false);
        controller.press();
        controller.started(true);
        assert_eq!(controller.cancel(), Some(Effect::Cancel));
        assert_eq!(controller.phase(), Phase::Starting);
        assert_eq!(controller.press(), None);
        controller.released();
        assert_eq!(controller.phase(), Phase::Idle);
        assert_eq!(controller.press(), Some(Effect::Start));
        assert!(!controller.cancelled());
    }

    #[test]
    fn cancel_while_starting_releases_the_microphone_once_it_opens() {
        let mut controller = Controller::new(false);
        controller.press();
        assert_eq!(controller.cancel(), None);
        assert_eq!(controller.started(true), Some(Effect::Cancel));
        controller.released();
        assert_eq!(controller.phase(), Phase::Idle);
    }

    #[test]
    fn a_failed_start_returns_to_idle_without_owning_the_recorder() {
        let mut controller = Controller::new(false);
        controller.press();
        controller.release(false);
        assert_eq!(controller.started(false), None);
        assert_eq!(controller.phase(), Phase::Idle);
    }

    #[test]
    fn only_the_current_recordings_time_limit_finishes_it() {
        let mut controller = Controller::new(false);
        controller.press();
        controller.started(true);
        let first = controller.recording();
        controller.release(false);
        controller.finished();
        controller.press();
        controller.started(true);
        assert_eq!(controller.timeout(first), None);
        assert_eq!(
            controller.timeout(controller.recording()),
            Some(Effect::Finish)
        );
    }

    #[test]
    fn toggling_hands_free_during_recording_keeps_active_stop_rule_until_next_run() {
        // Push-to-talk started, then Hands-free toggled on mid-recording: release still stops it.
        let mut controller = Controller::new(false);
        assert_eq!(controller.press(), Some(Effect::Start));
        assert_eq!(controller.started(true), None);
        controller.set_hands_free(true);
        assert_eq!(controller.release(false), Some(Effect::Finish));
        assert_eq!(controller.phase(), Phase::Transcribing);
        controller.finished();

        // Next run uses the new hands-free mode; toggling it off mid-recording still waits for press.
        assert_eq!(controller.press(), Some(Effect::Start));
        assert_eq!(controller.started(true), None);
        controller.set_hands_free(false);
        assert_eq!(controller.release(false), None);
        assert_eq!(controller.press(), Some(Effect::Finish));
        controller.finished();
    }

    #[test]
    fn reset_clears_active_phases_and_ignores_stale_completions() {
        let mut controller = Controller::new(true);

        // Resetting from Starting clears latched hands-free/cancel/release state.
        assert_eq!(controller.press(), Some(Effect::Start));
        assert_eq!(controller.cancel(), None);
        controller.reset();
        assert_eq!(controller.phase(), Phase::Idle);
        assert!(!controller.cancelled());
        assert_eq!(controller.started(true), None);
        assert_eq!(controller.press(), Some(Effect::Start));

        // Resetting from Transcribing allows a fresh start immediately and ignores stale finished().
        assert_eq!(controller.started(true), None);
        let first_recording = controller.recording();
        assert_eq!(controller.press(), Some(Effect::Finish));
        assert_eq!(controller.phase(), Phase::Transcribing);
        controller.reset();
        assert_eq!(controller.phase(), Phase::Idle);
        assert_eq!(controller.press(), Some(Effect::Start));
        controller.finished();
        controller.released();
        assert_eq!(controller.timeout(first_recording), None);
        assert_eq!(controller.phase(), Phase::Starting);
    }
}
