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
    let contains = |outer: &ForegroundEvent, inner: &ForegroundEvent| {
        outer.start_time() <= inner.start_time() && inner.end_time() <= outer.end_time()
    };
    // Longest first, so an input or draw comes before the action, task or view inside it.
    let blocks = &incident.contributors;
    for (index, block) in blocks.iter().enumerate() {
        if blocks[..index].iter().any(|outer| contains(outer, block)) {
            continue;
        }
        let cause = blocks[index..]
            .iter()
            .rfind(|inner| contains(block, inner))
            .unwrap_or(block);
        let stall = match block.duration().as_secs() {
            ..5 => "1s",
            5..30 => "5s",
            _ => "30s",
        };
        super::report_failure("main_thread_hang", stall, &name(cause));
    }
}

fn name(event: &ForegroundEvent) -> String {
    match event {
        ForegroundEvent::TaskPoll(task) => {
            format!("{}:{}", task.location.file(), task.location.line())
        }
        ForegroundEvent::Action(action) => action.name.to_owned(),
        ForegroundEvent::Input(input) => input.kind.to_owned(),
        ForegroundEvent::View(view) => view.name.to_owned(),
        ForegroundEvent::Draw(_) => "draw".to_owned(),
        ForegroundEvent::Present(_) => "present".to_owned(),
        ForegroundEvent::SmallPolls(_) => "small_polls".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use gpui::profiler::{
        ActionTiming,
        hang::{HangIncident, HangTrigger},
        journal::{ForegroundEvent, FrameSnapshot, InputTiming, IntervalBoundary},
    };

    use crate::telemetry;

    /// Contributors as GPUI hands them over, longest first.
    fn incident(trigger: HangTrigger, contributors: Vec<ForegroundEvent>) -> HangIncident {
        let start = contributors[0].start_time();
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

    fn action(base: Instant, name: &'static str, from_ms: u64, to_ms: u64) -> ForegroundEvent {
        ForegroundEvent::Action(ActionTiming {
            name,
            start: base + Duration::from_millis(from_ms),
            end: base + Duration::from_millis(to_ms),
        })
    }

    #[test]
    fn a_blocked_main_thread_is_one_sentry_issue_per_cause() {
        let base = Instant::now();
        let key_down = ForegroundEvent::Input(InputTiming {
            kind: "key_down",
            start: base,
            end: base + Duration::from_millis(2_000),
            caused_invalidation: true,
        });
        let _consent = telemetry::consent_test_guard();
        telemetry::set_crash_reporting_enabled(true);
        let captured = telemetry::capture_sanitized(|| {
            super::report(&incident(
                HangTrigger::Threshold,
                vec![key_down, action(base, "workspace::NewNote", 10, 1_990)],
            ));
            super::report(&incident(
                HangTrigger::Threshold,
                vec![
                    action(base, "workspace::OpenSettings", 0, 6_000),
                    action(base, "workspace::NewNote", 7_000, 8_100),
                ],
            ));
            super::report(&incident(
                HangTrigger::LateFrame,
                vec![action(base, "workspace::Undo", 0, 2_000)],
            ));
        });
        telemetry::set_crash_reporting_enabled(false);

        assert_eq!(
            telemetry::fingerprints(&captured),
            [
                ["main_thread_hang", "1s", "workspace::NewNote"],
                ["main_thread_hang", "5s", "workspace::OpenSettings"],
                ["main_thread_hang", "1s", "workspace::NewNote"],
            ]
        );
    }
}
