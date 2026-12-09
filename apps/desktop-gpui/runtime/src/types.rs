use std::sync::Arc;

use serde::{Deserialize, Serialize};

macro_rules! resource_id {
    ($name:ident) => {
        #[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(pub Arc<str>);

        impl From<String> for $name {
            fn from(value: String) -> Self {
                Self(value.into())
            }
        }
    };
}

resource_id!(SessionId);
resource_id!(DocumentId);
resource_id!(HumanId);
resource_id!(AttachmentId);

#[derive(Clone, Debug, thiserror::Error)]
pub enum ServiceError {
    #[error(
        "The runtime is starting or its work queue is full. Wait for readiness or pending work."
    )]
    Busy,
    #[error("The runtime is closed.")]
    Closed,
    #[error("Request cancelled.")]
    Cancelled,
    #[error("The record changed or was removed. Reload before saving.")]
    Conflict,
    #[error("Unsupported: {0}")]
    Unsupported(Arc<str>),
    #[error("{0}")]
    Failed(Arc<str>),
}

pub type Result<T> = std::result::Result<T, ServiceError>;

pub(crate) fn failure(error: impl std::fmt::Display) -> ServiceError {
    ServiceError::Failed(error.to_string().into())
}

#[derive(Clone, Debug)]
pub enum LoadState<T> {
    Pending {
        previous: Option<Arc<T>>,
    },
    Ready(Arc<T>),
    Error {
        previous: Option<Arc<T>>,
        error: ServiceError,
    },
    Unsupported {
        previous: Option<Arc<T>>,
        reason: Arc<str>,
    },
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Generation(u64);

impl Generation {
    pub fn advance(&mut self) -> Self {
        self.0 = self.0.checked_add(1).expect("request generation exhausted");
        *self
    }
}

#[derive(Default)]
pub struct RequestGate {
    generation: Generation,
    cancellation: crate::CancellationToken,
}

impl RequestGate {
    pub fn begin(&mut self) -> (Generation, crate::CancellationToken) {
        self.cancellation.cancel();
        self.cancellation = crate::CancellationToken::new();
        (self.generation.advance(), self.cancellation.clone())
    }

    pub fn is_current(&self, generation: Generation) -> bool {
        self.generation == generation && !self.cancellation.is_cancelled()
    }

    pub fn cancel(&self) {
        self.cancellation.cancel();
    }
}

impl Drop for RequestGate {
    fn drop(&mut self) {
        self.cancel();
    }
}

#[derive(Clone, Debug)]
pub struct SessionSummary {
    pub id: SessionId,
    pub title: Arc<str>,
    pub updated_at: Arc<str>,
    pub created_at: Arc<str>,
    pub folder_path: Arc<str>,
    pub tag_line: Arc<str>,
    /// Start and end of the calendar event the note was created from (the live event when it
    /// still exists, else the copy saved on the note); empty for notes without one.
    pub event_start: Arc<str>,
    pub event_end: Arc<str>,
    /// Whether that event lasts all day, so its bounds are calendar dates rather than instants.
    pub event_all_day: bool,
    /// Whether this note is linked to a calendar event (even if its live event was removed).
    pub has_event: bool,
    /// Whether this note has any persisted content beyond its title (memo text/media, summary,
    /// transcript words, attachments/audio, manual participants, tags, lock, or pending capture).
    pub has_content: bool,
}

impl SessionSummary {
    /// When the note happened: its event's start, else its creation time (shipping's timeline key).
    pub fn starts_at(&self) -> &str {
        if self.event_start.is_empty() {
            &self.created_at
        } else {
            &self.event_start
        }
    }
}

#[derive(Clone, Debug)]
pub struct LibraryQuery {
    pub search: Arc<str>,
    pub offset: u32,
    /// Up to 200 rows are served from the page cache; larger requests read straight through.
    pub limit: u32,
    /// Orders the whole library oldest first instead of newest first.
    pub oldest: bool,
}

impl Default for LibraryQuery {
    fn default() -> Self {
        Self {
            search: "".into(),
            offset: 0,
            limit: 100,
            oldest: false,
        }
    }
}

#[derive(Clone, Debug)]
pub struct LibraryPage {
    pub items: Arc<[SessionSummary]>,
    pub offset: u32,
    pub has_more: bool,
}

#[derive(Clone, Debug, Deserialize)]
pub struct DocumentSnapshot {
    pub id: DocumentId,
    pub session_id: SessionId,
    pub body_format: Arc<str>,
    /// Exact stored bytes, including unknown nodes, marks and attributes.
    pub body: Arc<str>,
    pub updated_at: Arc<str>,
    /// Monotonic runtime DB observation order assigned by the serialized database worker.
    /// `None` for unsaved notes or synthetic snapshots.
    #[serde(skip)]
    pub observed_seq: Option<u64>,
}

impl DocumentSnapshot {
    /// The memo of a session that has none yet, as shipping's empty editor shows it. The first
    /// save creates the document (id = session id, as shipping's memo upsert does); it never
    /// replaces a memo that exists by then.
    pub fn unsaved_note(session: SessionId) -> Self {
        Self {
            id: DocumentId(session.0.clone()),
            session_id: session,
            body_format: "prosemirror_json".into(),
            body: r#"{"type":"doc","content":[{"type":"paragraph"}]}"#.into(),
            updated_at: "".into(),
            observed_seq: None,
        }
    }

    /// Not stored yet: see [`Self::unsaved_note`].
    pub fn is_unsaved(&self) -> bool {
        self.updated_at.is_empty()
    }

    /// Whether `self` and `other` hold identical stored document fields, ignoring runtime
    /// observation order.
    pub fn same_revision_content(&self, other: &Self) -> bool {
        self.id == other.id
            && self.session_id == other.session_id
            && self.body_format == other.body_format
            && self.body == other.body
            && self.updated_at == other.updated_at
    }

    /// Compares two snapshots of the same document by `updated_at` revision ordering.
    /// Unsaved snapshots sort strictly before any saved snapshot; RFC 3339 timestamps compare
    /// chronologically, with lexicographic fallback for synthetic or non-RFC 3339 values.
    pub fn cmp_revision(&self, other: &Self) -> std::cmp::Ordering {
        match (self.is_unsaved(), other.is_unsaved()) {
            (true, true) => std::cmp::Ordering::Equal,
            (true, false) => std::cmp::Ordering::Less,
            (false, true) => std::cmp::Ordering::Greater,
            (false, false) => match (
                chrono::DateTime::parse_from_rfc3339(&self.updated_at),
                chrono::DateTime::parse_from_rfc3339(&other.updated_at),
            ) {
                (Ok(a), Ok(b)) => a.cmp(&b),
                _ => self.updated_at.as_ref().cmp(other.updated_at.as_ref()),
            },
        }
    }

    /// Whether `self` is strictly newer than `other`.
    ///
    /// When both snapshots carry a runtime DB observation sequence, strict DB observation order
    /// takes precedence over wall-clock `updated_at` and stored content so synced rollbacks,
    /// same-millisecond writes, and reverts back to an earlier body/timestamp still advance;
    /// callers should check [`Self::same_revision_content`] only to skip redundant rebuilds.
    /// Synthetic snapshots without an observation sequence fall back to [`Self::cmp_revision`]
    /// and treat identical stored content as not newer.
    pub fn is_newer_than(&self, other: &Self) -> bool {
        if self.is_unsaved() || other.is_unsaved() {
            return !self.is_unsaved();
        }
        match (self.observed_seq, other.observed_seq) {
            (Some(a), Some(b)) => a > b,
            _ => !self.same_revision_content(other) && self.cmp_revision(other).is_gt(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct OpenSession {
    pub summary: SessionSummary,
    pub note: Option<DocumentSnapshot>,
}

#[derive(Clone, Debug)]
pub struct SaveDocument {
    pub base: DocumentSnapshot,
    pub body: Arc<str>,
}

#[derive(Clone, Debug)]
pub struct RenameSession {
    pub base: SessionSummary,
    pub title: Arc<str>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot(body: &str, updated_at: &str, observed_seq: Option<u64>) -> DocumentSnapshot {
        DocumentSnapshot {
            id: DocumentId("doc-1".into()),
            session_id: SessionId("sess-1".into()),
            body_format: "prosemirror_json".into(),
            body: body.into(),
            updated_at: updated_at.into(),
            observed_seq,
        }
    }

    #[test]
    fn document_snapshot_ordering_prefers_observation_seq_and_preserves_synthetic_fallback() {
        let base = snapshot("v1", "2026-01-01T10:01:00.000Z", Some(10));
        let same_obs = snapshot("v1", "2026-01-01T10:01:00.000Z", Some(10));
        assert!(!same_obs.is_newer_than(&base));

        let reverted_later_obs = snapshot("v1", "2026-01-01T10:01:00.000Z", Some(20));
        assert!(reverted_later_obs.same_revision_content(&base));
        assert!(reverted_later_obs.is_newer_than(&base));

        let rollback_newer_obs = snapshot("synced", "2026-01-01T10:00:00.000Z", Some(11));
        assert!(rollback_newer_obs.is_newer_than(&base));

        let same_ms_newer_obs = snapshot("same-ms", "2026-01-01T10:01:00.000Z", Some(11));
        assert!(same_ms_newer_obs.is_newer_than(&base));

        let stale_older_obs = snapshot("stale", "2099-01-01T00:00:00.000Z", Some(9));
        assert!(!stale_older_obs.is_newer_than(&base));

        let synthetic_same = snapshot("v1", "2026-01-01T10:01:00.000Z", None);
        let synthetic_newer = snapshot("synth", "2026-01-01T10:02:00.000Z", None);
        let synthetic_older = snapshot("synth-old", "2026-01-01T10:00:00.000Z", None);
        assert!(!synthetic_same.is_newer_than(&base));
        assert!(synthetic_newer.is_newer_than(&base));
        assert!(!synthetic_older.is_newer_than(&base));

        let unsaved = DocumentSnapshot::unsaved_note(SessionId("sess-1".into()));
        assert!(base.is_newer_than(&unsaved));
        assert!(!unsaved.is_newer_than(&base));
    }
}
