//! Notes whose editors take no edits for now. A deletion holds its notes while their drafts
//! save, so no newer edit can miss the tombstone, which rejects later saves. Every editor of
//! a held note is read-only, including one opened during the hold.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use desktop_runtime::SessionId;
use gpui::{App, Global};

/// Monotonic per-session publication-source edit epoch bumped synchronously on the UI thread
/// whenever a note's title input or summary editor records an edit. Memo edits do not advance this
/// epoch because shared snapshots publish only the note title and summary. Background cloud
/// workers read it through `CloudHost` without blocking on the host dispatcher so unsaved summary
/// or title edits arriving after a flush are never clobbered.
#[derive(Clone, Default)]
pub struct EditorRevisions {
    per_session: Arc<Mutex<HashMap<SessionId, u64>>>,
}

impl Global for EditorRevisions {}

impl EditorRevisions {
    pub fn record_summary_edit(session: &SessionId, cx: &mut App) {
        cx.default_global::<Self>().bump(session);
    }

    pub fn record_title_edit(session: &SessionId, cx: &mut App) {
        cx.default_global::<Self>().bump(session);
    }

    pub fn bump(&self, session: &SessionId) -> u64 {
        let mut map = self.per_session.lock().unwrap_or_else(|e| e.into_inner());
        let entry = map.entry(session.clone()).or_insert(0);
        *entry = entry.wrapping_add(1);
        *entry
    }

    pub fn current(&self, session: &SessionId) -> u64 {
        self.per_session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(session)
            .copied()
            .unwrap_or(0)
    }
}

/// Each note's active holds; a note stays held until all of them are released.
#[derive(Default)]
pub struct NoteHolds(HashMap<SessionId, usize>);

impl Global for NoteHolds {}

impl NoteHolds {
    pub fn held(cx: &App, id: &SessionId) -> bool {
        cx.try_global::<Self>()
            .is_some_and(|holds| holds.0.contains_key(id))
    }

    /// Holds `ids` until the returned hold is released; overlapping holds don't end each other.
    pub fn hold(ids: Vec<SessionId>, cx: &mut App) -> NoteHold {
        let holds = &mut cx.default_global::<Self>().0;
        for id in &ids {
            *holds.entry(id.clone()).or_default() += 1;
        }
        NoteHold(ids)
    }
}

#[must_use = "a dropped hold keeps its notes read-only"]
pub struct NoteHold(Vec<SessionId>);

impl NoteHold {
    pub fn release(self, cx: &mut App) {
        let holds = &mut cx.default_global::<NoteHolds>().0;
        for id in self.0 {
            if let Some(count) = holds.get_mut(&id) {
                *count -= 1;
                if *count == 0 {
                    holds.remove(&id);
                }
            }
        }
    }
}
