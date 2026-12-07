use std::sync::Arc;

use tokio::sync::watch;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ServerDraining;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DrainPhase {
    Accepting,
    Draining,
}

#[derive(Clone)]
pub struct SessionGate {
    inner: Arc<Inner>,
}

struct Inner {
    state: watch::Sender<GateState>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GateState {
    Accepting { active: usize },
    Draining { active: usize },
}

impl GateState {
    fn phase(self) -> DrainPhase {
        match self {
            Self::Accepting { .. } => DrainPhase::Accepting,
            Self::Draining { .. } => DrainPhase::Draining,
        }
    }

    fn active(self) -> usize {
        match self {
            Self::Accepting { active } | Self::Draining { active } => active,
        }
    }
}

pub struct SessionPermit {
    inner: Arc<Inner>,
}

impl SessionGate {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Inner {
                state: watch::channel(GateState::Accepting { active: 0 }).0,
            }),
        }
    }

    pub fn begin_drain(&self) {
        self.inner.state.send_if_modified(|state| match *state {
            GateState::Accepting { active } => {
                *state = GateState::Draining { active };
                true
            }
            GateState::Draining { .. } => false,
        });
    }

    pub fn phase(&self) -> DrainPhase {
        self.inner.state.borrow().phase()
    }

    pub fn is_draining(&self) -> bool {
        self.phase() == DrainPhase::Draining
    }

    pub fn active(&self) -> usize {
        self.inner.state.borrow().active()
    }

    pub fn try_acquire(&self) -> Result<SessionPermit, ServerDraining> {
        let mut acquired = false;
        self.inner.state.send_if_modified(|state| match *state {
            GateState::Accepting { active } => {
                *state = GateState::Accepting { active: active + 1 };
                acquired = true;
                true
            }
            GateState::Draining { .. } => false,
        });
        if !acquired {
            return Err(ServerDraining);
        }

        Ok(SessionPermit {
            inner: self.inner.clone(),
        })
    }

    pub async fn wait_until_idle(&self) {
        let mut state = self.inner.state.subscribe();
        while state.borrow_and_update().active() != 0 {
            if state.changed().await.is_err() {
                return;
            }
        }
    }
}

impl Default for SessionGate {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for SessionPermit {
    fn drop(&mut self) {
        self.inner.release();
    }
}

impl Inner {
    fn release(&self) {
        self.state.send_modify(|state| match state {
            GateState::Accepting { active } | GateState::Draining { active } => {
                debug_assert!(*active > 0);
                *active -= 1;
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn acquire_is_rejected_after_drain_starts() {
        let gate = SessionGate::new();
        let permit = gate.try_acquire().unwrap();
        assert_eq!(gate.active(), 1);

        gate.begin_drain();
        assert!(gate.is_draining());
        assert_eq!(gate.try_acquire().map(|_| ()), Err(ServerDraining));
        assert_eq!(gate.active(), 1);

        drop(permit);
        assert_eq!(gate.active(), 0);
    }

    #[tokio::test]
    async fn wait_until_idle_resolves_when_the_last_permit_drops() {
        let gate = SessionGate::new();
        let permit = gate.try_acquire().unwrap();
        gate.begin_drain();

        let wait = gate.wait_until_idle();
        tokio::pin!(wait);
        tokio::select! {
            _ = &mut wait => panic!("gate became idle while a session was still held"),
            _ = tokio::time::sleep(Duration::from_millis(20)) => {}
        }

        drop(permit);
        tokio::time::timeout(Duration::from_secs(1), wait)
            .await
            .expect("idle wait should finish after the last session ends");
    }

    #[tokio::test]
    async fn idle_transition_is_observed_before_the_waiter_subscribes() {
        let gate = SessionGate::new();
        let permit = gate.try_acquire().unwrap();
        gate.begin_drain();
        drop(permit);

        tokio::time::timeout(Duration::from_secs(1), gate.wait_until_idle())
            .await
            .expect("idle state should be retained for late waiters");
    }
}
