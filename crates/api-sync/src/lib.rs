mod config;
mod error;
mod live_docs;
mod routes;
mod shared_notes;
mod snapshot;
mod state;

pub use config::{ReplicaConfig, SharedNotesConfig, SyncConfig};
pub use error::{Result, SyncError};
pub use routes::{
    cloudsync_router, device_router, e2ee_witness_router, internal_witness_wake_router,
    live_socket_router, openapi, replica_router, session_share_router, web_edit_router,
};
pub use shared_notes::{
    SharedNotesState, authenticated_router as authenticated_shared_notes_router,
    openapi as shared_notes_openapi, recap_openapi as shared_note_recap_openapi,
    router as shared_notes_router,
};
pub use state::{AppState, LiveSessionDraining, LiveSessionGate, LiveSessionPermit, ReplicaState};
