use crate::events::*;

pub trait ListenerRuntime: anlg_storage::StorageRuntime {
    fn emit_lifecycle(&self, event: SessionLifecycleEvent);
    fn emit_capture_lifecycle(&self, event: SessionLifecycleEvent, capture_id: Option<&str>) {
        let _ = capture_id;
        self.emit_lifecycle(event);
    }
    fn capture_is_current(&self, capture_id: &str) -> bool {
        let _ = capture_id;
        true
    }
    fn protected_audio_sessions(&self) -> std::io::Result<std::collections::HashSet<String>> {
        Ok(std::collections::HashSet::new())
    }
    fn emit_progress(&self, event: SessionProgressEvent);
    fn emit_error(&self, event: SessionErrorEvent);
    fn emit_data(&self, event: SessionDataEvent);
}
