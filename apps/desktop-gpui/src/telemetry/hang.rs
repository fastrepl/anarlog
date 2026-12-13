//! Reports the main thread blocking for a second or longer, which users see as a frozen app.

use std::time::Duration;

use gpui::{
    App,
    profiler::{
        hang::{HangIncident, HangMonitorConfig, HangTrigger},
        journal::ForegroundEvent,
    },
};

/// Unoptimized builds routinely block longer, so they only report blocks of five seconds.
const THRESHOLD: Duration = if cfg!(debug_assertions) {
    Duration::from_secs(5)
} else {
    Duration::from_secs(1)
};

pub(super) fn start(cx: &mut App) {
    let config = HangMonitorConfig {
        threshold: THRESHOLD,
        frame_budget: THRESHOLD,
        interval: Duration::from_secs(1),
    };
    crate::log_err!(cx.start_hang_monitor(config, |poll| poll.incidents.iter().for_each(report)));
}

/// One Sentry issue per cause: the source line that spawned the blocking task, or the action,
/// input or view that blocked. Only code names leave the device, never what the work was about.
fn report(incident: &HangIncident) {
    if incident.trigger != HangTrigger::Threshold {
        return;
    }
    // Longest first: an input or draw contains the action, task or view that blocked it.
    let (Some(longest), Some(cause)) =
        (incident.contributors.first(), incident.contributors.last())
    else {
        return;
    };
    let stall = match longest.duration().as_secs() {
        ..5 => "1s",
        5..30 => "5s",
        _ => "30s",
    };
    let cause = match cause {
        ForegroundEvent::TaskPoll(task) => {
            format!("{}:{}", task.location.file(), task.location.line())
        }
        ForegroundEvent::Action(action) => action.name.to_owned(),
        ForegroundEvent::Input(input) => input.kind.to_owned(),
        ForegroundEvent::View(view) => view.name.to_owned(),
        ForegroundEvent::Draw(_) => "draw".to_owned(),
        ForegroundEvent::Present(_) => "present".to_owned(),
        ForegroundEvent::SmallPolls(_) => "small_polls".to_owned(),
    };
    super::report_failure("main_thread_hang", stall, &cause);
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use gpui::profiler::{
        ActionTiming,
        hang::{HangIncident, HangTrigger},
        journal::{ForegroundEvent, FrameSnapshot, IntervalBoundary},
    };

    use crate::telemetry;

    fn blocked(name: &'static str, seconds: u64, trigger: HangTrigger) -> HangIncident {
        let start = Instant::now();
        let contributors = vec![ForegroundEvent::Action(ActionTiming {
            name,
            start,
            end: start + Duration::from_secs(seconds),
        })];
        HangIncident {
            snapshot: FrameSnapshot {
                interval_start: start,
                boundary: IntervalBoundary::Idle { ended_at: start },
                events: contributors.clone(),
                small_polls: Vec::new(),
                dropped_events: 0,
                journal_discontinuous: false,
            },
            trigger,
            contributors,
            during_active_use: true,
        }
    }

    #[test]
    fn a_blocked_main_thread_is_one_sentry_issue_per_cause() {
        let _consent = telemetry::consent_test_guard();
        telemetry::set_crash_reporting_enabled(true);
        let captured = telemetry::capture_sanitized(|| {
            super::report(&blocked("workspace::NewNote", 2, HangTrigger::Threshold));
            super::report(&blocked("workspace::NewNote", 12, HangTrigger::Threshold));
            super::report(&blocked("workspace::Undo", 2, HangTrigger::LateFrame));
        });
        telemetry::set_crash_reporting_enabled(false);

        assert_eq!(
            telemetry::fingerprints(&captured),
            [
                ["main_thread_hang", "1s", "workspace::NewNote"],
                ["main_thread_hang", "5s", "workspace::NewNote"],
            ]
        );
    }
}
