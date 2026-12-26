use std::time::Duration;

use crate::BatchEvent;

pub const RESPONSE_TIMEOUT: Duration = Duration::from_secs(30);

pub trait BatchRuntime: Send + Sync + 'static {
    fn emit(&self, event: BatchEvent);

    fn is_cancelled(&self) -> bool {
        false
    }

    fn response_timeout(&self) -> Duration {
        RESPONSE_TIMEOUT
    }
}
