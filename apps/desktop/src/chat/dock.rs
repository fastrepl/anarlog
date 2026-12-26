use std::time::{Duration, Instant};

use gpui::{App, Context, Task};

use super::{ChatView, state::ChatMode};

const IDLE: Duration = Duration::from_millis(1200);
const POINTER_HOLD: Duration = Duration::from_secs(1);
const SETTLE: Duration = Duration::from_millis(700);
const STIFFNESS: f32 = 11.;

struct Motion {
    start: Instant,
    from: f32,
    velocity: f32,
}

#[derive(Default)]
pub(super) struct Dock {
    away: bool,
    motion: Option<Motion>,
    pointer_at: Option<Instant>,
    idle: Option<Task<()>>,
}

impl Dock {
    fn position(&self, now: Instant) -> (f32, f32) {
        let target = if self.away { 1. } else { 0. };
        let Some(motion) = &self.motion else {
            return (target, 0.);
        };
        let elapsed = now.saturating_duration_since(motion.start);
        if elapsed >= SETTLE {
            return (target, 0.);
        }
        let time = elapsed.as_secs_f32();
        let distance = motion.from - target;
        let drift = motion.velocity + STIFFNESS * distance;
        let decay = (-STIFFNESS * time).exp();
        (
            (target + (distance + drift * time) * decay).clamp(0., 1.),
            (motion.velocity - STIFFNESS * drift * time) * decay,
        )
    }
}

impl ChatView {
    pub(super) fn dock_away(&self, cx: &App) -> f32 {
        self.dock.position(cx.background_executor().now()).0
    }

    pub(super) fn is_dock_moving(&self, cx: &App) -> bool {
        self.dock.motion.as_ref().is_some_and(|motion| {
            cx.background_executor()
                .now()
                .saturating_duration_since(motion.start)
                < SETTLE
        })
    }

    pub(crate) fn memo_typed(&mut self, cx: &mut Context<Self>) {
        let now = cx.background_executor().now();
        let pointing = self
            .dock
            .pointer_at
            .is_some_and(|at| now.saturating_duration_since(at) < POINTER_HOLD);
        if self.mode != ChatMode::FloatingClosed || pointing {
            return;
        }
        self.dock.idle = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(IDLE).await;
            let _ = this.update(cx, |this, cx| this.move_dock(false, cx));
        }));
        self.move_dock(true, cx);
    }

    pub(super) fn pointer_near_dock(&mut self, cx: &mut Context<Self>) {
        self.dock.pointer_at = Some(cx.background_executor().now());
        self.dock.idle = None;
        self.move_dock(false, cx);
    }

    fn move_dock(&mut self, away: bool, cx: &mut Context<Self>) {
        if self.dock.away == away {
            return;
        }
        let still = cx.reduce_motion() || (!cx.is_test() && crate::platform::os::reduce_motion());
        let start = cx.background_executor().now();
        let (from, velocity) = self.dock.position(start);
        self.dock.motion = (!still).then_some(Motion {
            start,
            from,
            velocity,
        });
        self.dock.away = away;
        cx.notify();
    }
}
