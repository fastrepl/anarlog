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

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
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
    NotStarted(Arc<str>),
    #[error("{0}")]
    Failed(Arc<str>),
}

pub type Result<T> = std::result::Result<T, ServiceError>;

pub const PROFILE_IN_USE: &str = "Profile is already open in another process: {path}";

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
    pub event_start: Arc<str>,
    pub event_end: Arc<str>,
    pub event_all_day: bool,
    pub event_color: Arc<str>,
    pub has_event: bool,
    pub has_content: bool,
    pub meeting_kind: Option<MeetingKind>,
}

impl SessionSummary {
    pub fn starts_at(&self) -> &str {
        if self.event_start.is_empty() {
            &self.created_at
        } else {
            &self.event_start
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MeetingKind {
    OneOnOne,
    TeamSync,
    Interview,
    Planning,
    CustomerCall,
    DesignReview,
    Presentation,
}

impl MeetingKind {
    pub const ALL: [Self; 7] = [
        Self::OneOnOne,
        Self::TeamSync,
        Self::Interview,
        Self::Planning,
        Self::CustomerCall,
        Self::DesignReview,
        Self::Presentation,
    ];

    pub fn key(self) -> &'static str {
        match self {
            Self::OneOnOne => "one-on-one",
            Self::TeamSync => "team-sync",
            Self::Interview => "interview",
            Self::Planning => "planning",
            Self::CustomerCall => "customer-call",
            Self::DesignReview => "design-review",
            Self::Presentation => "presentation",
        }
    }

    pub fn from_key(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.key() == key)
    }
}

#[derive(Clone, Debug)]
pub struct LibraryQuery {
    pub search: Arc<str>,
    pub offset: u32,
    pub limit: u32,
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
    pub body: Arc<str>,
    pub updated_at: Arc<str>,
    #[serde(skip)]
    pub observed_seq: Option<u64>,
}

impl DocumentSnapshot {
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

    pub fn is_unsaved(&self) -> bool {
        self.updated_at.is_empty()
    }

    pub fn awaits_first_store(&self) -> bool {
        !self.is_unsaved() && self.observed_seq == Some(0)
    }

    pub fn same_revision_content(&self, other: &Self) -> bool {
        self.id == other.id
            && self.session_id == other.session_id
            && self.body_format == other.body_format
            && self.body == other.body
            && self.updated_at == other.updated_at
    }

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
