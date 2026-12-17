use std::time::Duration;

use gpui::{
    App,
    profiler::{
        hang::{HangIncident, HangMonitorConfig, HangTrigger},
        journal::ForegroundEvent,
    },
};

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
    let diag = std::env::var_os("ANARLOG_DIAG_TICKS").is_some();
    crate::log_err!(cx.start_hang_monitor(config, move |poll| {
        poll.incidents.iter().for_each(|incident| {
            if diag {
                for block in &incident.contributors {
                    eprintln!(
                        "diag hang {} {} {} {}ms",
                        diag_now(),
                        if incident.trigger == HangTrigger::Threshold {
                            "threshold"
                        } else {
                            "other"
                        },
                        name(block),
                        block.duration().as_millis()
                    );
                }
            }
            report(incident)
        })
    }));
    if diag {
        let (tx, mut rx) = futures::channel::mpsc::unbounded::<()>();
        std::thread::spawn(move || {
            while tx.unbounded_send(()).is_ok() {
                std::thread::sleep(Duration::from_millis(250));
            }
        });
        cx.spawn(async move |cx| {
            let mut n = 0u64;
            while futures::StreamExt::next(&mut rx).await.is_some() {
                n += 1;
                eprintln!("diag tick {} {n}", diag_now());
                let flag = std::env::temp_dir().join("anarlog-diag-theme");
                if let Ok(theme) = std::fs::read_to_string(&flag) {
                    std::fs::remove_file(&flag).unwrap();
                    eprintln!("diag theme {}", theme.trim());
                    cx.update(|cx| crate::product::settings::apply_theme(theme.trim(), cx));
                }
                cx.update(|cx| cx.refresh_windows());
            }
        })
        .detach();
    }
}

pub fn diag_now() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |at| at.as_millis())
}

fn report(incident: &HangIncident) {
    if incident.trigger != HangTrigger::Threshold {
        return;
    }
    let contains = |outer: &ForegroundEvent, inner: &ForegroundEvent| {
        outer.start_time() <= inner.start_time() && inner.end_time() <= outer.end_time()
    };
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
