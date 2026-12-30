use std::sync::{Arc, Mutex, Weak};

use crate::{RuntimeHandle, Services};

pub trait DraftSource: Send + Sync {
    fn has_unsaved_text(&self, session_id: &str) -> bool;
    fn expect_move(&self, session_id: &str, before: (&str, &str), after: Option<(&str, &str)>);
}

pub(crate) type Drafts = Arc<Mutex<Vec<Weak<dyn DraftSource>>>>;

impl RuntimeHandle {
    pub fn track_drafts<T: DraftSource + 'static>(&self, source: &Arc<T>) {
        let source: Weak<dyn DraftSource> = Arc::downgrade(source) as Weak<T>;
        let mut drafts = self.drafts.lock().expect("drafts lock");
        drafts.retain(|source| source.strong_count() > 0);
        drafts.push(source);
    }
}

impl Services {
    pub fn has_unsaved_text(&self, session_id: &str) -> bool {
        self.drafts
            .lock()
            .expect("drafts lock")
            .iter()
            .filter_map(Weak::upgrade)
            .any(|source| source.has_unsaved_text(session_id))
    }

    pub fn expect_move(&self, session_id: &str, before: (&str, &str), after: Option<(&str, &str)>) {
        self.drafts
            .lock()
            .expect("drafts lock")
            .iter()
            .filter_map(Weak::upgrade)
            .for_each(|source| source.expect_move(session_id, before, after));
    }
}
