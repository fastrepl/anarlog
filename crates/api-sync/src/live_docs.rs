//! Live CRDT documents for shared notes.
//!
//! Each web-editable shared note may own a Yjs document that concurrent editors
//! mutate through a WebSocket relay. Durable state lives in Supabase as a
//! compacted state blob plus an ordered update log; every sync instance loads
//! that state on demand, appends the updates it relays, and polls the log so
//! peers connected to other Fly Machines converge without a shared broker. The
//! existing snapshot/revision path stays the durable fallback: clients flush the
//! CRDT document back into the snapshot through the regular web-edit route.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hmac::{Hmac, KeyInit, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use tokio::sync::{Mutex, mpsc};
use yrs::sync::{Message, SyncMessage};
use yrs::updates::decoder::Decode;
use yrs::updates::encoder::Encode;
use yrs::{ClientID, Doc, ReadTxn, StateVector, Transact, Update};

use crate::error::{Result, SyncError};
use crate::state::AppState;

pub(crate) const MAX_LIVE_UPDATE_BYTES: usize = 1024 * 1024;
pub(crate) const MAX_LIVE_STATE_BYTES: usize = 8 * 1024 * 1024;
pub(crate) const LIVE_TICKET_TTL: Duration = Duration::from_secs(60);
const LIVE_RPC_TIMEOUT: Duration = Duration::from_secs(5);
const LIVE_POLL_INTERVAL: Duration = Duration::from_millis(1500);
const LIVE_IDLE_UNLOAD: Duration = Duration::from_secs(30);
const LIVE_UPDATE_PAGE: i64 = 256;
const COMPACT_AFTER_UPDATES: u32 = 200;
const TICKET_DOMAIN: &[u8] = b"anarlog-live-ticket-v1:";
const MAX_LIVE_RPC_RESPONSE_BYTES: usize = MAX_LIVE_STATE_BYTES + 256 * 1024;
const MAX_CONTROL_FRAME_BYTES: usize = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum LiveCapability {
    Editor,
    Viewer,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LiveAccess {
    pub(crate) share_id: String,
    pub(crate) capability: LiveCapability,
    pub(crate) access_version: i64,
    pub(crate) content_revision: i64,
}

#[derive(Serialize, Deserialize)]
struct TicketClaims {
    share_id: String,
    user_id: String,
    capability: LiveCapability,
    content_revision: i64,
    expires_at: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LiveTicket {
    pub(crate) share_id: String,
    pub(crate) user_id: String,
    pub(crate) capability: LiveCapability,
    pub(crate) content_revision: i64,
}

fn ticket_mac(secret: &str) -> Hmac<Sha256> {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes())
        .expect("HMAC accepts service-role keys of any size");
    mac.update(TICKET_DOMAIN);
    mac
}

pub(crate) fn issue_ticket(
    secret: &str,
    user_id: &str,
    access: &LiveAccess,
    now_unix: i64,
) -> String {
    let claims = TicketClaims {
        share_id: access.share_id.clone(),
        user_id: user_id.to_string(),
        capability: access.capability,
        content_revision: access.content_revision,
        expires_at: now_unix + LIVE_TICKET_TTL.as_secs() as i64,
    };
    let payload =
        URL_SAFE_NO_PAD.encode(serde_json::to_vec(&claims).expect("ticket claims serialize"));
    let mut mac = ticket_mac(secret);
    mac.update(payload.as_bytes());
    let signature = URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes());
    format!("{payload}.{signature}")
}

pub(crate) fn verify_ticket(secret: &str, ticket: &str, now_unix: i64) -> Option<LiveTicket> {
    if ticket.len() > 2048 {
        return None;
    }
    let (payload, signature) = ticket.split_once('.')?;
    let signature = URL_SAFE_NO_PAD.decode(signature).ok()?;
    let mut mac = ticket_mac(secret);
    mac.update(payload.as_bytes());
    mac.verify_slice(&signature).ok()?;
    let claims: TicketClaims =
        serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload).ok()?).ok()?;
    if claims.expires_at <= now_unix {
        return None;
    }
    Some(LiveTicket {
        share_id: claims.share_id,
        user_id: claims.user_id,
        capability: claims.capability,
        content_revision: claims.content_revision,
    })
}

pub(crate) fn encode_hex(bytes: &[u8]) -> String {
    let mut encoded = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        encoded.push(char::from_digit(u32::from(byte >> 4), 16).unwrap());
        encoded.push(char::from_digit(u32::from(byte & 0x0f), 16).unwrap());
    }
    encoded
}

pub(crate) fn decode_hex(value: &str) -> Option<Vec<u8>> {
    if !value.len().is_multiple_of(2) {
        return None;
    }
    value
        .as_bytes()
        .chunks(2)
        .map(|pair| {
            let high = (pair[0] as char).to_digit(16)?;
            let low = (pair[1] as char).to_digit(16)?;
            Some((high * 16 + low) as u8)
        })
        .collect()
}

#[derive(Deserialize)]
struct PostgrestError {
    code: String,
}

async fn rpc<RequestBody, Row>(
    state: &AppState,
    function: &str,
    request: &RequestBody,
) -> Result<Vec<Row>>
where
    RequestBody: Serialize + ?Sized,
    Row: serde::de::DeserializeOwned,
{
    let mut response = state
        .client
        .post(format!(
            "{}/rest/v1/rpc/{function}",
            state.config.supabase_url
        ))
        .header("apikey", &state.config.supabase_service_role_key)
        .bearer_auth(&state.config.supabase_service_role_key)
        .timeout(LIVE_RPC_TIMEOUT)
        .json(request)
        .send()
        .await
        .map_err(|error| {
            tracing::warn!(%error, function, "live document RPC request failed");
            SyncError::SnapshotServiceUnavailable
        })?;
    let status = response.status();
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|error| {
        tracing::warn!(%error, function, "live document RPC response could not be read");
        SyncError::SnapshotServiceUnavailable
    })? {
        if bytes.len().saturating_add(chunk.len()) > MAX_LIVE_RPC_RESPONSE_BYTES {
            tracing::warn!(%status, function, "live document RPC response was too large");
            return Err(SyncError::SnapshotServiceUnavailable);
        }
        bytes.extend_from_slice(&chunk);
    }
    if !status.is_success() {
        let code = serde_json::from_slice::<PostgrestError>(&bytes)
            .ok()
            .map(|error| error.code);
        tracing::warn!(%status, ?code, function, "live document RPC was rejected");
        return match code.as_deref() {
            Some("42501") => Err(SyncError::SnapshotPublicationForbidden),
            Some("22023") => Err(SyncError::BadRequest(
                "Live document update is invalid".to_string(),
            )),
            _ => Err(SyncError::SnapshotServiceUnavailable),
        };
    }
    serde_json::from_slice::<Vec<Row>>(&bytes).map_err(|error| {
        tracing::warn!(%error, function, "live document RPC response was invalid");
        SyncError::SnapshotServiceUnavailable
    })
}

#[derive(Serialize)]
struct ResolveAccessRequest<'a> {
    p_share_id: &'a str,
    p_actor_user_id: &'a str,
}

#[derive(Deserialize)]
struct ResolveAccessRow {
    share_id: String,
    capability: String,
    access_version: i64,
    content_revision: i64,
}

pub(crate) async fn resolve_access(
    state: &AppState,
    share_id: &str,
    user_id: &str,
) -> Result<LiveAccess> {
    let mut rows: Vec<ResolveAccessRow> = rpc(
        state,
        "resolve_session_share_live_access",
        &ResolveAccessRequest {
            p_share_id: share_id,
            p_actor_user_id: user_id,
        },
    )
    .await?;
    let Some(row) = rows.pop() else {
        return Err(SyncError::SharedNoteNotFound);
    };
    if !rows.is_empty() || row.share_id != share_id || row.access_version < 1 {
        return Err(SyncError::SnapshotServiceUnavailable);
    }
    let capability = match row.capability.as_str() {
        "editor" => LiveCapability::Editor,
        "viewer" => LiveCapability::Viewer,
        _ => return Err(SyncError::SnapshotServiceUnavailable),
    };
    Ok(LiveAccess {
        share_id: row.share_id,
        capability,
        access_version: row.access_version,
        content_revision: row.content_revision,
    })
}

#[derive(Serialize)]
struct ReadDocumentRequest<'a> {
    p_share_id: &'a str,
}

#[derive(Deserialize)]
struct ReadDocumentRow {
    state_hex: Option<String>,
    compacted_through_seq: i64,
    updates: Vec<UpdateRow>,
}

#[derive(Deserialize)]
struct UpdateRow {
    seq: i64,
    update_hex: String,
}

#[derive(Serialize)]
struct ReadUpdatesRequest<'a> {
    p_share_id: &'a str,
    p_after_seq: i64,
    p_limit: i64,
}

#[derive(Serialize)]
struct AppendUpdateRequest<'a> {
    p_share_id: &'a str,
    p_actor_user_id: &'a str,
    p_update_hex: &'a str,
    p_require_empty: bool,
}

#[derive(Deserialize)]
struct AppendUpdateRow {
    outcome: String,
    seq: Option<i64>,
}

#[derive(Serialize)]
struct CompactRequest<'a> {
    p_share_id: &'a str,
    p_state_hex: &'a str,
    p_through_seq: i64,
}

#[derive(Deserialize)]
struct CompactRow {
    compacted_through_seq: i64,
}

#[derive(Deserialize)]
struct CompactedSeqRow {
    compacted_through_seq: i64,
}

#[derive(Debug, PartialEq, Eq)]
enum CompactionProbe {
    Known(Option<i64>),
    MetadataUnavailable,
}

async fn read_document(state: &AppState, share_id: &str) -> Result<ReadDocumentRow> {
    let mut rows: Vec<ReadDocumentRow> = rpc(
        state,
        "read_session_share_live_document",
        &ReadDocumentRequest {
            p_share_id: share_id,
        },
    )
    .await?;
    rows.pop().ok_or(SyncError::SnapshotServiceUnavailable)
}

async fn read_compacted_through_seq(state: &AppState, share_id: &str) -> Result<CompactionProbe> {
    let response = state
        .client
        .get(format!(
            "{}/rest/v1/session_share_live_documents",
            state.config.supabase_url
        ))
        .header("apikey", &state.config.supabase_service_role_key)
        .bearer_auth(&state.config.supabase_service_role_key)
        .query(&[
            ("select", "compacted_through_seq".to_string()),
            ("share_id", format!("eq.{share_id}")),
        ])
        .timeout(LIVE_RPC_TIMEOUT)
        .send()
        .await
        .map_err(|error| {
            tracing::warn!(%error, "live document compaction metadata request failed");
            SyncError::SnapshotServiceUnavailable
        })?;
    let status = response.status();
    if status == reqwest::StatusCode::NOT_FOUND {
        return Ok(CompactionProbe::MetadataUnavailable);
    }
    if !status.is_success() {
        tracing::warn!(%status, "live document compaction metadata request was rejected");
        return Err(SyncError::SnapshotServiceUnavailable);
    }
    let rows: Vec<CompactedSeqRow> = response.json().await.map_err(|error| {
        tracing::warn!(%error, "live document compaction metadata response was invalid");
        SyncError::SnapshotServiceUnavailable
    })?;
    Ok(CompactionProbe::Known(
        rows.first().map(|row| row.compacted_through_seq),
    ))
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum AppendOutcome {
    Appended(i64),
    NotEmpty,
}

async fn append_update(
    state: &AppState,
    share_id: &str,
    user_id: &str,
    update: &[u8],
    require_empty: bool,
) -> Result<AppendOutcome> {
    let mut rows: Vec<AppendUpdateRow> = rpc(
        state,
        "append_session_share_live_update",
        &AppendUpdateRequest {
            p_share_id: share_id,
            p_actor_user_id: user_id,
            p_update_hex: &encode_hex(update),
            p_require_empty: require_empty,
        },
    )
    .await?;
    let Some(row) = rows.pop() else {
        return Err(SyncError::SnapshotServiceUnavailable);
    };
    match (row.outcome.as_str(), row.seq) {
        ("appended", Some(seq)) if seq > 0 => Ok(AppendOutcome::Appended(seq)),
        ("not_empty", None) => Ok(AppendOutcome::NotEmpty),
        _ => Err(SyncError::SnapshotServiceUnavailable),
    }
}

pub(crate) type PeerId = u64;

/// A frame queued for one peer's socket writer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Outbound {
    Binary(Vec<u8>),
    Control(String),
}

/// Frames a peer may have queued before it is considered stalled and dropped;
/// a dropped peer reconnects and resyncs from the authoritative document.
pub(crate) const PEER_OUTBOUND_CAPACITY: usize = 256;

pub(crate) type PeerSender = mpsc::Sender<Outbound>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EntryLifecycle {
    Active,
    Unloaded,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PollerState {
    Stopped,
    Running,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CompactionState {
    Idle,
    Compacting {
        through_seq: i64,
        snapshot_updates: u32,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SeededState {
    polled_through: i64,
    compacted_through: i64,
    updates_since_compaction: u32,
    compaction: CompactionState,
}

/// Explicit persistence state synchronized with persisted rows in Supabase.
/// Keeping cursor state on `Unseeded` lets notes with only legacy vacuous
/// rows still request snapshot seeding (`seedRequired: true`) without
/// re-polling already-seen vacuous sequences or losing monotonic cursors.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SeedState {
    Unseeded {
        polled_through: i64,
        compacted_through: i64,
        updates_since_compaction: u32,
    },
    Seeded(SeededState),
}

impl SeedState {
    fn is_unseeded(&self) -> bool {
        matches!(self, Self::Unseeded { .. })
    }

    fn polled_through(&self) -> i64 {
        match self {
            Self::Unseeded { polled_through, .. } => *polled_through,
            Self::Seeded(seeded) => seeded.polled_through,
        }
    }

    fn record_local_append(&mut self, seq: i64) {
        match *self {
            Self::Unseeded {
                polled_through,
                compacted_through,
                updates_since_compaction,
            } => {
                // Only advance the poll cursor when our append is strictly
                // contiguous with what we have already observed.
                let (next_polled, next_updates) = if seq == polled_through + 1 {
                    (seq, updates_since_compaction.saturating_add(1))
                } else {
                    (polled_through, updates_since_compaction)
                };
                *self = Self::Seeded(SeededState {
                    polled_through: next_polled,
                    compacted_through,
                    updates_since_compaction: next_updates,
                    compaction: CompactionState::Idle,
                });
            }
            Self::Seeded(ref mut seeded) => {
                // Only advance the poll cursor when our append is strictly
                // contiguous; otherwise keep polling from `polled_through` so
                // updates from other instances are never skipped.
                if seq == seeded.polled_through + 1 {
                    seeded.polled_through = seq;
                    seeded.updates_since_compaction =
                        seeded.updates_since_compaction.saturating_add(1);
                }
            }
        }
    }

    fn record_polled_update(&mut self, seq: i64, doc_seeded: bool) {
        match self {
            Self::Unseeded {
                polled_through,
                compacted_through,
                updates_since_compaction,
            } => {
                if seq <= *polled_through {
                    return;
                }
                let next_updates = updates_since_compaction.saturating_add(1);
                if doc_seeded {
                    *self = Self::Seeded(SeededState {
                        polled_through: seq,
                        compacted_through: *compacted_through,
                        updates_since_compaction: next_updates,
                        compaction: CompactionState::Idle,
                    });
                } else {
                    *polled_through = seq;
                    *updates_since_compaction = next_updates;
                }
            }
            Self::Seeded(seeded) => {
                if seq <= seeded.polled_through {
                    return;
                }
                seeded.polled_through = seq;
                seeded.updates_since_compaction = seeded.updates_since_compaction.saturating_add(1);
            }
        }
    }

    fn record_remote_compaction_metadata(&mut self, remote_compacted_through: i64) {
        match self {
            Self::Unseeded {
                polled_through,
                compacted_through,
                updates_since_compaction,
            } => {
                if remote_compacted_through > *compacted_through {
                    *compacted_through = remote_compacted_through;
                    let tail_bound =
                        u32::try_from(polled_through.saturating_sub(*compacted_through))
                            .unwrap_or(u32::MAX);
                    *updates_since_compaction = (*updates_since_compaction).min(tail_bound);
                }
            }
            Self::Seeded(seeded) => {
                if remote_compacted_through > seeded.compacted_through {
                    seeded.compacted_through = remote_compacted_through;
                    if matches!(seeded.compaction, CompactionState::Idle) {
                        let tail_bound = u32::try_from(
                            seeded
                                .polled_through
                                .saturating_sub(seeded.compacted_through),
                        )
                        .unwrap_or(u32::MAX);
                        seeded.updates_since_compaction =
                            seeded.updates_since_compaction.min(tail_bound);
                    }
                }
            }
        }
    }

    fn record_compacted_sync(
        &mut self,
        remote_compacted_through: i64,
        max_seq: i64,
        newly_applied_updates: u32,
        uncompacted_tail_count: u32,
        doc_seeded: bool,
    ) {
        let new_polled = self
            .polled_through()
            .max(remote_compacted_through)
            .max(max_seq);
        match self {
            Self::Unseeded {
                polled_through,
                compacted_through,
                updates_since_compaction,
            } => {
                let prev_compacted = *compacted_through;
                let next_compacted = prev_compacted.max(remote_compacted_through);
                let next_updates = if remote_compacted_through > prev_compacted {
                    uncompacted_tail_count
                } else {
                    updates_since_compaction.saturating_add(newly_applied_updates)
                };
                if doc_seeded {
                    *self = Self::Seeded(SeededState {
                        polled_through: new_polled,
                        compacted_through: next_compacted,
                        updates_since_compaction: next_updates,
                        compaction: CompactionState::Idle,
                    });
                } else {
                    *polled_through = new_polled;
                    *compacted_through = next_compacted;
                    *updates_since_compaction = next_updates;
                }
            }
            Self::Seeded(seeded) => {
                let prev_compacted = seeded.compacted_through;
                seeded.polled_through = new_polled;
                if remote_compacted_through > prev_compacted {
                    seeded.compacted_through = remote_compacted_through;
                    if matches!(seeded.compaction, CompactionState::Idle) {
                        seeded.updates_since_compaction = uncompacted_tail_count;
                    }
                } else {
                    seeded.updates_since_compaction = seeded
                        .updates_since_compaction
                        .saturating_add(newly_applied_updates);
                }
            }
        }
    }

    fn begin_compaction(&mut self) -> Option<i64> {
        let Self::Seeded(seeded) = self else {
            return None;
        };
        if seeded.compaction != CompactionState::Idle
            || seeded.updates_since_compaction < COMPACT_AFTER_UPDATES
            || seeded.polled_through <= seeded.compacted_through
            || seeded.polled_through == 0
        {
            return None;
        }
        let through_seq = seeded.polled_through;
        let snapshot_updates = seeded.updates_since_compaction;
        seeded.compaction = CompactionState::Compacting {
            through_seq,
            snapshot_updates,
        };
        Some(through_seq)
    }

    fn finish_compaction(&mut self, remote_compacted_through: Option<i64>) {
        let Self::Seeded(seeded) = self else {
            return;
        };
        let CompactionState::Compacting {
            through_seq,
            snapshot_updates,
        } = std::mem::replace(&mut seeded.compaction, CompactionState::Idle)
        else {
            return;
        };
        let Some(remote) = remote_compacted_through else {
            return;
        };
        seeded.compacted_through = seeded.compacted_through.max(remote);
        if remote >= through_seq {
            let remaining = seeded
                .updates_since_compaction
                .saturating_sub(snapshot_updates);
            if remote > through_seq {
                let tail_bound = u32::try_from(
                    seeded
                        .polled_through
                        .saturating_sub(seeded.compacted_through),
                )
                .unwrap_or(u32::MAX);
                seeded.updates_since_compaction = remaining.min(tail_bound);
            } else {
                seeded.updates_since_compaction = remaining;
            }
        }
    }
}

fn update_carries_changes(decoded: &Update, current_sv: &StateVector, unseeded: bool) -> bool {
    if decoded.is_empty() {
        return false;
    }
    let has_new_insertions = decoded.insertions(true).iter().any(|(client_id, ranges)| {
        let known = current_sv.get(client_id);
        ranges.iter().any(|range| range.end > known)
    });
    if has_new_insertions {
        return true;
    }
    // Delete-only updates are valid edits against seeded content (e.g. Backspace),
    // but cannot seed an unseeded document that has no items to delete.
    !unseeded && !decoded.delete_set().is_empty()
}

fn new_insertion_clients(decoded: &Update, current_sv: &StateVector) -> Vec<ClientID> {
    decoded
        .insertions(true)
        .iter()
        .filter_map(|(client_id, ranges)| {
            let known = current_sv.get(client_id);
            ranges
                .iter()
                .any(|range| range.end > known)
                .then_some(*client_id)
        })
        .collect()
}

fn update_is_from_rejected_seed(decoded: &Update, rejected_clients: &[ClientID]) -> bool {
    let insertions = decoded.insertions(true);
    if insertions
        .iter()
        .any(|(client_id, _)| rejected_clients.contains(client_id))
    {
        return true;
    }
    insertions.is_empty()
        && !decoded.delete_set().is_empty()
        && decoded
            .delete_set()
            .iter()
            .all(|(client_id, _)| rejected_clients.contains(client_id))
}

fn reset_frames(doc: &Doc) -> Vec<Outbound> {
    let txn = doc.transact();
    vec![
        Outbound::Control(control_frame(&ControlMessage::Reset)),
        Outbound::Binary(encode_frame(&Message::Sync(SyncMessage::SyncStep2(
            txn.encode_state_as_update_v1(&StateVector::default()),
        )))),
    ]
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum PeerSeedState {
    /// Relay sent `seedRequired: true` to this peer; its first non-vacuous
    /// update must either win the conditional append against an unseeded
    /// document or reset the peer to the winner's state.
    AwaitingSeed,
    /// This peer's seed attempt lost the race and the relay sent `Reset`;
    /// ignore trailing in-flight frames (such as the handshake `SyncStep2`
    /// echoing the rejected seed) from the discarded Yjs client(s) until the
    /// peer edits from a fresh post-reset document.
    ResetSent { rejected_clients: Vec<ClientID> },
    /// Peer is synchronized with the seeded document.
    Synced,
}

struct PeerState {
    sender: PeerSender,
    seed_state: PeerSeedState,
}

struct LiveDocInner {
    lifecycle: EntryLifecycle,
    poller: PollerState,
    seed_state: SeedState,
    doc: Doc,
    peers: HashMap<PeerId, PeerState>,
    next_peer: PeerId,
}

impl LiveDocInner {
    fn apply(&mut self, update: &[u8]) -> Result<bool> {
        let update = Update::decode_v1(update)
            .map_err(|_| SyncError::BadRequest("Live document update is invalid".to_string()))?;
        let before = self.doc.transact().state_vector();
        let mut txn = self.doc.transact_mut();
        txn.apply_update(update)
            .map_err(|_| SyncError::BadRequest("Live document update is invalid".to_string()))?;
        let deleted = !txn.delete_set().is_empty();
        drop(txn);
        Ok(deleted || before != self.doc.transact().state_vector())
    }

    fn broadcast(&mut self, from: Option<PeerId>, frame: &[u8]) {
        self.peers.retain(|peer_id, peer| {
            if Some(*peer_id) == from {
                return true;
            }
            peer.sender
                .try_send(Outbound::Binary(frame.to_vec()))
                .is_ok()
        });
    }

    /// Atomically queues `frames` for `peer_id` while holding `LiveDocInner`.
    /// Returns `false` and removes the peer if it is gone or its bounded queue
    /// cannot accept every frame.
    fn enqueue_to_peer(&mut self, peer_id: PeerId, frames: Vec<Outbound>) -> bool {
        if frames.is_empty() {
            return true;
        }
        let delivered = self
            .peers
            .get(&peer_id)
            .and_then(|peer| peer.sender.try_reserve_many(frames.len()).ok())
            .is_some_and(|permits| {
                for (permit, frame) in permits.zip(frames) {
                    permit.send(frame);
                }
                true
            });
        if !delivered {
            // A peer that cannot take a direct reply (stalled or gone) is
            // dropped rather than left with a partial protocol exchange.
            self.peers.remove(&peer_id);
        }
        delivered
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FrameOutcome {
    Continue,
    Disconnect,
}

enum AttachOutcome {
    Attached {
        peer_id: PeerId,
        frames: Vec<Vec<u8>>,
        seed_required: bool,
        start_poller: bool,
    },
    Unloaded(PeerSender),
}

pub(crate) struct LiveDoc {
    share_id: String,
    inner: Mutex<LiveDocInner>,
}

impl LiveDoc {
    async fn try_attach_peer(
        &self,
        capability: LiveCapability,
        sender: PeerSender,
    ) -> AttachOutcome {
        let mut inner = self.inner.lock().await;
        if inner.lifecycle == EntryLifecycle::Unloaded {
            return AttachOutcome::Unloaded(sender);
        }
        let peer_id = inner.next_peer;
        inner.next_peer += 1;
        let seed_required = inner.seed_state.is_unseeded() && capability == LiveCapability::Editor;
        let peer_seed_state = if seed_required {
            PeerSeedState::AwaitingSeed
        } else {
            PeerSeedState::Synced
        };
        inner.peers.insert(
            peer_id,
            PeerState {
                sender,
                seed_state: peer_seed_state,
            },
        );
        let txn = inner.doc.transact();
        let frames = vec![
            encode_frame(&Message::Sync(SyncMessage::SyncStep1(txn.state_vector()))),
            encode_frame(&Message::Sync(SyncMessage::SyncStep2(
                txn.encode_state_as_update_v1(&StateVector::default()),
            ))),
        ];
        drop(txn);
        let start_poller = match inner.poller {
            PollerState::Stopped => {
                inner.poller = PollerState::Running;
                true
            }
            PollerState::Running => false,
        };
        AttachOutcome::Attached {
            peer_id,
            frames,
            seed_required,
            start_poller,
        }
    }
}

#[derive(Clone, Default)]
pub struct LiveDocs {
    // Lock ordering invariant: whenever both locks are acquired, lock `docs`
    // before `LiveDoc::inner`.
    docs: Arc<Mutex<HashMap<String, Arc<LiveDoc>>>>,
}

pub(crate) fn encode_frame(message: &Message) -> Vec<u8> {
    message.encode_v1()
}

pub(crate) fn decode_frame(frame: &[u8]) -> Result<Message> {
    Message::decode_v1(frame)
        .map_err(|_| SyncError::BadRequest("Live document message is invalid".to_string()))
}

/// What a connected peer receives after the handshake.
#[derive(Serialize)]
#[serde(rename_all = "snake_case", tag = "type")]
pub(crate) enum ControlMessage {
    #[serde(rename_all = "camelCase")]
    Ready {
        capability: LiveCapability,
        content_revision: i64,
        seed_required: bool,
    },
    Reset,
}

/// Control messages a connected peer may send on the WebSocket text channel.
#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", tag = "type")]
pub(crate) enum ClientControlMessage {
    SeedSkipped,
}

pub(crate) fn parse_client_control_frame(text: &str) -> Option<ClientControlMessage> {
    if text.len() > MAX_CONTROL_FRAME_BYTES {
        return None;
    }
    serde_json::from_str(text).ok()
}

struct CompactedSync {
    page_full: bool,
    polled_through: i64,
}

impl LiveDocs {
    async fn load(&self, state: &AppState, share_id: &str) -> Result<Arc<LiveDoc>> {
        if let Some(existing) = self.docs.lock().await.get(share_id).cloned() {
            return Ok(existing);
        }
        let row = read_document(state, share_id).await?;
        let page_full = row.updates.len() as i64 >= LIVE_UPDATE_PAGE;
        let uncompacted_count = u32::try_from(row.updates.len()).unwrap_or(u32::MAX);
        let doc = Doc::new();
        let mut polled_through = row.compacted_through_seq;
        {
            let mut txn = doc.transact_mut();
            if let Some(state_hex) = row.state_hex.as_deref() {
                let bytes = decode_hex(state_hex).ok_or(SyncError::SnapshotServiceUnavailable)?;
                let update =
                    Update::decode_v1(&bytes).map_err(|_| SyncError::SnapshotServiceUnavailable)?;
                txn.apply_update(update)
                    .map_err(|_| SyncError::SnapshotServiceUnavailable)?;
            }
            for update in row.updates {
                let bytes =
                    decode_hex(&update.update_hex).ok_or(SyncError::SnapshotServiceUnavailable)?;
                let update_value =
                    Update::decode_v1(&bytes).map_err(|_| SyncError::SnapshotServiceUnavailable)?;
                txn.apply_update(update_value)
                    .map_err(|_| SyncError::SnapshotServiceUnavailable)?;
                polled_through = polled_through.max(update.seq);
            }
        }
        let seed_state = if !doc.transact().state_vector().is_empty() {
            SeedState::Seeded(SeededState {
                polled_through,
                compacted_through: row.compacted_through_seq,
                updates_since_compaction: uncompacted_count,
                compaction: CompactionState::Idle,
            })
        } else {
            SeedState::Unseeded {
                polled_through,
                compacted_through: row.compacted_through_seq,
                updates_since_compaction: uncompacted_count,
            }
        };
        let live = Arc::new(LiveDoc {
            share_id: share_id.to_string(),
            inner: Mutex::new(LiveDocInner {
                lifecycle: EntryLifecycle::Active,
                poller: PollerState::Stopped,
                seed_state,
                doc,
                peers: HashMap::new(),
                next_peer: 1,
            }),
        });
        if page_full {
            // The bootstrap RPC returns only the first page of uncompacted updates;
            // page through the rest so long logs never need a single oversized read.
            self.refresh(state, &live).await?;
        }
        let mut docs = self.docs.lock().await;
        if let Some(existing) = docs.get(share_id) {
            return Ok(Arc::clone(existing));
        }
        docs.insert(share_id.to_string(), Arc::clone(&live));
        Ok(live)
    }

    /// Registers a peer, returning its id, the handshake frames it must receive
    /// first (sync step 1 + step 2) and whether the document still needs seeding.
    pub(crate) async fn join(
        &self,
        state: &AppState,
        share_id: &str,
        capability: LiveCapability,
        mut sender: PeerSender,
    ) -> Result<(Arc<LiveDoc>, PeerId, Vec<Vec<u8>>, bool)> {
        loop {
            let live = self.load(state, share_id).await?;
            match live.try_attach_peer(capability, sender).await {
                AttachOutcome::Attached {
                    peer_id,
                    frames,
                    seed_required,
                    start_poller,
                } => {
                    if start_poller {
                        tokio::spawn(poll_loop(self.clone(), state.clone(), Arc::clone(&live)));
                    }
                    return Ok((live, peer_id, frames, seed_required));
                }
                AttachOutcome::Unloaded(returned_sender) => {
                    // Entry transitioned to `Unloaded` between map lookup and attach;
                    // retry so we never attach a peer or poller to a detached doc.
                    sender = returned_sender;
                }
            }
        }
    }

    pub(crate) async fn leave(&self, live: &LiveDoc, peer_id: PeerId) {
        live.inner.lock().await.peers.remove(&peer_id);
    }

    /// Handles one inbound JSON control message from `peer_id`.
    pub(crate) async fn handle_control(
        &self,
        live: &LiveDoc,
        peer_id: PeerId,
        capability: LiveCapability,
        control: ClientControlMessage,
    ) {
        if capability != LiveCapability::Editor {
            return;
        }
        match control {
            ClientControlMessage::SeedSkipped => {
                let mut inner = live.inner.lock().await;
                if let Some(peer) = inner.peers.get_mut(&peer_id)
                    && matches!(peer.seed_state, PeerSeedState::AwaitingSeed)
                {
                    peer.seed_state = PeerSeedState::Synced;
                }
            }
        }
    }

    /// Handles one inbound binary frame from `peer_id`, queueing any direct
    /// replies onto that peer's outbound channel while holding `live.inner`.
    pub(crate) async fn handle_frame(
        &self,
        state: &AppState,
        live: &LiveDoc,
        peer_id: PeerId,
        user_id: &str,
        capability: LiveCapability,
        frame: &[u8],
    ) -> Result<FrameOutcome> {
        if frame.len() > MAX_LIVE_UPDATE_BYTES {
            return Err(SyncError::BadRequest(
                "Live document update is too large".to_string(),
            ));
        }
        match decode_frame(frame)? {
            Message::Sync(SyncMessage::SyncStep1(state_vector)) => {
                let mut inner = live.inner.lock().await;
                let diff = inner.doc.transact().encode_diff_v1(&state_vector);
                let reply =
                    Outbound::Binary(encode_frame(&Message::Sync(SyncMessage::SyncStep2(diff))));
                Ok(if inner.enqueue_to_peer(peer_id, vec![reply]) {
                    FrameOutcome::Continue
                } else {
                    FrameOutcome::Disconnect
                })
            }
            Message::Sync(SyncMessage::SyncStep2(update)) => {
                if capability != LiveCapability::Editor {
                    // Viewers answer our sync step 1 with a step 2 that carries
                    // nothing we accept; drop it instead of treating it as an edit.
                    return Ok(FrameOutcome::Continue);
                }
                self.apply_from_peer(state, live, peer_id, user_id, &update)
                    .await
            }
            Message::Sync(SyncMessage::Update(update)) => {
                if capability != LiveCapability::Editor {
                    return Err(SyncError::SnapshotPublicationForbidden);
                }
                self.apply_from_peer(state, live, peer_id, user_id, &update)
                    .await
            }
            Message::Awareness(_) | Message::AwarenessQuery => {
                // Presence is a later phase; frames are ignored rather than relayed.
                Ok(FrameOutcome::Continue)
            }
            Message::Auth(_) | Message::Custom(_, _) => Err(SyncError::BadRequest(
                "Live document message is invalid".to_string(),
            )),
        }
    }

    async fn apply_from_peer(
        &self,
        state: &AppState,
        live: &LiveDoc,
        peer_id: PeerId,
        user_id: &str,
        update: &[u8],
    ) -> Result<FrameOutcome> {
        enum PeerUpdateAction {
            Ignore,
            Disconnect,
            Append {
                require_empty: bool,
                seed_clients: Vec<ClientID>,
            },
        }

        let action = {
            let mut inner = live.inner.lock().await;
            let decoded = Update::decode_v1(update).map_err(|_| {
                SyncError::BadRequest("Live document update is invalid".to_string())
            })?;
            let Some(peer_seed_state) = inner
                .peers
                .get(&peer_id)
                .map(|peer| peer.seed_state.clone())
            else {
                return Ok(FrameOutcome::Disconnect);
            };
            let current_sv = inner.doc.transact().state_vector();
            match peer_seed_state {
                PeerSeedState::AwaitingSeed => {
                    if !update_carries_changes(&decoded, &current_sv, true) {
                        PeerUpdateAction::Ignore
                    } else {
                        let seed_clients = new_insertion_clients(&decoded, &current_sv);
                        if inner.seed_state.is_unseeded() {
                            PeerUpdateAction::Append {
                                require_empty: true,
                                seed_clients,
                            }
                        } else {
                            // Another peer already seeded this document on this
                            // relay (or via polling). Queue Reset and its
                            // snapshot while still holding `live.inner` so any
                            // concurrent edit is either in the snapshot or
                            // queued after it.
                            if let Some(peer) = inner.peers.get_mut(&peer_id) {
                                peer.seed_state = PeerSeedState::ResetSent {
                                    rejected_clients: seed_clients,
                                };
                            }
                            let frames = reset_frames(&inner.doc);
                            if inner.enqueue_to_peer(peer_id, frames) {
                                PeerUpdateAction::Ignore
                            } else {
                                PeerUpdateAction::Disconnect
                            }
                        }
                    }
                }
                PeerSeedState::ResetSent { rejected_clients } => {
                    let unseeded = inner.seed_state.is_unseeded();
                    if !update_carries_changes(&decoded, &current_sv, unseeded)
                        || update_is_from_rejected_seed(&decoded, &rejected_clients)
                    {
                        PeerUpdateAction::Ignore
                    } else {
                        PeerUpdateAction::Append {
                            require_empty: false,
                            seed_clients: Vec::new(),
                        }
                    }
                }
                PeerSeedState::Synced => {
                    let unseeded = inner.seed_state.is_unseeded();
                    if !update_carries_changes(&decoded, &current_sv, unseeded) {
                        PeerUpdateAction::Ignore
                    } else {
                        PeerUpdateAction::Append {
                            require_empty: false,
                            seed_clients: Vec::new(),
                        }
                    }
                }
            }
        };

        let (require_empty, seed_clients) = match action {
            PeerUpdateAction::Ignore => return Ok(FrameOutcome::Continue),
            PeerUpdateAction::Disconnect => return Ok(FrameOutcome::Disconnect),
            PeerUpdateAction::Append {
                require_empty,
                seed_clients,
            } => (require_empty, seed_clients),
        };

        let seq = match append_update(state, &live.share_id, user_id, update, require_empty).await?
        {
            AppendOutcome::Appended(seq) => seq,
            AppendOutcome::NotEmpty => {
                // Another peer or instance seeded first; pull the authoritative
                // document (including compacted state if its update tail is
                // empty) so this peer resets to the winner instead of merging
                // its local seed.
                let synced = self.sync_from_compacted_document(state, live).await?;
                if synced.page_full {
                    self.refresh(state, live).await?;
                }
                let mut inner = live.inner.lock().await;
                if let Some(peer) = inner.peers.get_mut(&peer_id) {
                    peer.seed_state = if seed_clients.is_empty() {
                        PeerSeedState::Synced
                    } else {
                        PeerSeedState::ResetSent {
                            rejected_clients: seed_clients,
                        }
                    };
                }
                let frames = reset_frames(&inner.doc);
                return Ok(if inner.enqueue_to_peer(peer_id, frames) {
                    FrameOutcome::Continue
                } else {
                    FrameOutcome::Disconnect
                });
            }
        };
        let mut inner = live.inner.lock().await;
        let changed = inner.apply(update)?;
        inner.seed_state.record_local_append(seq);
        if let Some(peer) = inner.peers.get_mut(&peer_id) {
            peer.seed_state = PeerSeedState::Synced;
        }
        if changed {
            let frame = encode_frame(&Message::Sync(SyncMessage::Update(update.to_vec())));
            inner.broadcast(Some(peer_id), &frame);
        }
        Ok(FrameOutcome::Continue)
    }

    /// Pulls updates appended by any instance (including this one) since the
    /// last poll and fans new content out to local peers.
    pub(crate) async fn refresh(&self, state: &AppState, live: &LiveDoc) -> Result<()> {
        loop {
            let after_seq = live.inner.lock().await.seed_state.polled_through();
            let rows: Vec<UpdateRow> = rpc(
                state,
                "read_session_share_live_updates",
                &ReadUpdatesRequest {
                    p_share_id: &live.share_id,
                    p_after_seq: after_seq,
                    p_limit: LIVE_UPDATE_PAGE,
                },
            )
            .await?;
            if rows.is_empty() {
                match read_compacted_through_seq(state, &live.share_id).await? {
                    CompactionProbe::Known(Some(remote_compacted))
                        if remote_compacted > after_seq =>
                    {
                        let synced = self.sync_from_compacted_document(state, live).await?;
                        if synced.page_full && synced.polled_through > after_seq {
                            continue;
                        }
                        return Ok(());
                    }
                    CompactionProbe::Known(Some(remote_compacted)) => {
                        live.inner
                            .lock()
                            .await
                            .seed_state
                            .record_remote_compaction_metadata(remote_compacted);
                        return Ok(());
                    }
                    CompactionProbe::Known(None) => return Ok(()),
                    CompactionProbe::MetadataUnavailable => {
                        let synced = self.sync_from_compacted_document(state, live).await?;
                        if synced.page_full && synced.polled_through > after_seq {
                            continue;
                        }
                        return Ok(());
                    }
                }
            }
            let count = rows.len() as i64;
            let has_gap = rows
                .iter()
                .scan(after_seq, |prev, row| {
                    let gap = row.seq > *prev + 1;
                    *prev = row.seq;
                    Some(gap)
                })
                .any(|gap| gap);
            if has_gap {
                // Another instance compacted past our cursor; reload the
                // compacted state and its trailing updates before continuing.
                let synced = self.sync_from_compacted_document(state, live).await?;
                if synced.page_full && synced.polled_through > after_seq {
                    continue;
                }
                return Ok(());
            }
            let decoded_rows: Vec<(i64, Vec<u8>)> = rows
                .into_iter()
                .map(|row| {
                    decode_hex(&row.update_hex)
                        .map(|bytes| (row.seq, bytes))
                        .ok_or(SyncError::SnapshotServiceUnavailable)
                })
                .collect::<Result<_>>()?;
            let mut inner = live.inner.lock().await;
            for (seq, bytes) in decoded_rows {
                if seq <= inner.seed_state.polled_through() {
                    continue;
                }
                let changed = inner.apply(&bytes)?;
                let doc_seeded = !inner.doc.transact().state_vector().is_empty();
                inner.seed_state.record_polled_update(seq, doc_seeded);
                if changed {
                    let frame = encode_frame(&Message::Sync(SyncMessage::Update(bytes)));
                    inner.broadcast(None, &frame);
                }
            }
            let current_polled = inner.seed_state.polled_through();
            drop(inner);
            if count < LIVE_UPDATE_PAGE || current_polled <= after_seq {
                return Ok(());
            }
        }
    }

    /// Reads the authoritative document row (compacted state + trailing updates),
    /// merges any state newer than our local cursor, and reports whether the
    /// update tail filled a full page together with the resulting cursor.
    async fn sync_from_compacted_document(
        &self,
        state: &AppState,
        live: &LiveDoc,
    ) -> Result<CompactedSync> {
        let row = read_document(state, &live.share_id).await?;
        let has_persisted_state =
            row.state_hex.is_some() || row.compacted_through_seq > 0 || !row.updates.is_empty();
        if !has_persisted_state {
            let polled_through = live.inner.lock().await.seed_state.polled_through();
            return Ok(CompactedSync {
                page_full: false,
                polled_through,
            });
        }
        let page_full = row.updates.len() as i64 >= LIVE_UPDATE_PAGE;
        let uncompacted_tail_count = u32::try_from(row.updates.len()).unwrap_or(u32::MAX);
        let decoded_updates: Vec<(i64, Vec<u8>)> = row
            .updates
            .into_iter()
            .map(|update| {
                decode_hex(&update.update_hex)
                    .map(|bytes| (update.seq, bytes))
                    .ok_or(SyncError::SnapshotServiceUnavailable)
            })
            .collect::<Result<_>>()?;

        let needs_compacted_state = {
            let inner = live.inner.lock().await;
            row.state_hex.is_some()
                && (inner.seed_state.is_unseeded()
                    || row.compacted_through_seq > inner.seed_state.polled_through())
        };
        let compacted_bytes = if needs_compacted_state {
            match row.state_hex.as_deref() {
                Some(state_hex) => {
                    Some(decode_hex(state_hex).ok_or(SyncError::SnapshotServiceUnavailable)?)
                }
                None => None,
            }
        } else {
            None
        };

        let mut inner = live.inner.lock().await;
        if let Some(bytes) = compacted_bytes
            && (inner.seed_state.is_unseeded()
                || row.compacted_through_seq > inner.seed_state.polled_through())
        {
            let before = inner.doc.transact().state_vector();
            if inner.apply(&bytes)? {
                let diff = inner.doc.transact().encode_diff_v1(&before);
                let frame = encode_frame(&Message::Sync(SyncMessage::Update(diff)));
                inner.broadcast(None, &frame);
            }
        }

        let prev_polled = inner
            .seed_state
            .polled_through()
            .max(row.compacted_through_seq);
        let mut max_seq = row.compacted_through_seq;
        let mut newly_applied: u32 = 0;
        for (seq, bytes) in decoded_updates {
            max_seq = max_seq.max(seq);
            if seq <= prev_polled {
                continue;
            }
            if inner.apply(&bytes)? {
                let frame = encode_frame(&Message::Sync(SyncMessage::Update(bytes)));
                inner.broadcast(None, &frame);
            }
            newly_applied = newly_applied.saturating_add(1);
        }
        let doc_seeded = !inner.doc.transact().state_vector().is_empty();
        inner.seed_state.record_compacted_sync(
            row.compacted_through_seq,
            max_seq,
            newly_applied,
            uncompacted_tail_count,
            doc_seeded,
        );
        let polled_through = inner.seed_state.polled_through();
        Ok(CompactedSync {
            page_full,
            polled_through,
        })
    }

    async fn maybe_compact(&self, state: &AppState, live: &LiveDoc) -> Result<()> {
        let (state_bytes, through_seq) = {
            let mut inner = live.inner.lock().await;
            if inner.lifecycle != EntryLifecycle::Active {
                return Ok(());
            }
            let Some(through_seq) = inner.seed_state.begin_compaction() else {
                return Ok(());
            };
            let state_bytes = inner
                .doc
                .transact()
                .encode_state_as_update_v1(&StateVector::default());
            if state_bytes.len() > MAX_LIVE_STATE_BYTES {
                inner.seed_state.finish_compaction(None);
                return Ok(());
            }
            (state_bytes, through_seq)
        };
        let result: Result<Vec<CompactRow>> = rpc(
            state,
            "compact_session_share_live_document",
            &CompactRequest {
                p_share_id: &live.share_id,
                p_state_hex: &encode_hex(&state_bytes),
                p_through_seq: through_seq,
            },
        )
        .await;
        match result {
            Ok(rows) => {
                let Some(remote_compacted) = rows.first().map(|row| row.compacted_through_seq)
                else {
                    live.inner.lock().await.seed_state.finish_compaction(None);
                    return Err(SyncError::SnapshotServiceUnavailable);
                };
                if remote_compacted < through_seq {
                    tracing::debug!(
                        share_id = %live.share_id,
                        "live document compaction was superseded"
                    );
                }
                live.inner
                    .lock()
                    .await
                    .seed_state
                    .finish_compaction(Some(remote_compacted));
                Ok(())
            }
            Err(error) => {
                live.inner.lock().await.seed_state.finish_compaction(None);
                Err(error)
            }
        }
    }

    async fn unload_if_idle(&self, live: &Arc<LiveDoc>) -> bool {
        let mut docs = self.docs.lock().await;
        let mut inner = live.inner.lock().await;
        if inner.lifecycle == EntryLifecycle::Unloaded {
            return true;
        }
        if !inner.peers.is_empty() {
            return false;
        }
        inner.lifecycle = EntryLifecycle::Unloaded;
        inner.poller = PollerState::Stopped;
        if docs
            .get(&live.share_id)
            .is_some_and(|current| Arc::ptr_eq(current, live))
        {
            docs.remove(&live.share_id);
        }
        true
    }
}

async fn poll_loop(docs: LiveDocs, state: AppState, live: Arc<LiveDoc>) {
    let mut idle_since: Option<tokio::time::Instant> = None;
    loop {
        tokio::time::sleep(LIVE_POLL_INTERVAL).await;
        if live.inner.lock().await.lifecycle == EntryLifecycle::Unloaded {
            return;
        }
        if let Err(error) = docs.refresh(&state, &live).await {
            tracing::warn!(%error, share_id = %live.share_id, "live document poll failed");
        } else if let Err(error) = docs.maybe_compact(&state, &live).await {
            tracing::warn!(%error, share_id = %live.share_id, "live document compaction failed");
        }
        let (has_peers, unloaded) = {
            let inner = live.inner.lock().await;
            (
                !inner.peers.is_empty(),
                inner.lifecycle == EntryLifecycle::Unloaded,
            )
        };
        if unloaded {
            return;
        }
        if has_peers {
            idle_since = None;
            continue;
        }
        let since = *idle_since.get_or_insert_with(tokio::time::Instant::now);
        if since.elapsed() >= LIVE_IDLE_UNLOAD && docs.unload_if_idle(&live).await {
            return;
        }
    }
}

pub(crate) fn control_frame(message: &ControlMessage) -> String {
    serde_json::to_string(message).expect("control serializes")
}

#[cfg(test)]
mod tests {
    use super::*;
    use yrs::{GetString, Text};

    fn access() -> LiveAccess {
        LiveAccess {
            share_id: "11111111-1111-4111-8111-111111111111".to_string(),
            capability: LiveCapability::Editor,
            access_version: 1,
            content_revision: 3,
        }
    }

    #[test]
    fn ticket_round_trips_and_expires() {
        let ticket = issue_ticket("secret", "user-1", &access(), 1_000);
        let verified = verify_ticket("secret", &ticket, 1_030).expect("ticket verifies");
        assert_eq!(verified.share_id, access().share_id);
        assert_eq!(verified.user_id, "user-1");
        assert_eq!(verified.capability, LiveCapability::Editor);
        assert_eq!(verified.content_revision, 3);
        assert!(verify_ticket("secret", &ticket, 1_060).is_none());
        assert!(verify_ticket("other", &ticket, 1_030).is_none());
    }

    #[test]
    fn tampered_tickets_are_rejected() {
        let ticket = issue_ticket("secret", "user-1", &access(), 1_000);
        let (payload, signature) = ticket.split_once('.').unwrap();
        let mut claims: serde_json::Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload).unwrap()).unwrap();
        claims["capability"] = serde_json::Value::String("editor".to_string());
        claims["user_id"] = serde_json::Value::String("user-2".to_string());
        let forged = format!(
            "{}.{signature}",
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(&claims).unwrap())
        );
        assert!(verify_ticket("secret", &forged, 1_030).is_none());
        assert!(verify_ticket("secret", "not-a-ticket", 1_030).is_none());
    }

    #[test]
    fn hex_round_trips() {
        let bytes = vec![0u8, 1, 15, 16, 170, 255];
        assert_eq!(encode_hex(&bytes), "00010f10aaff");
        assert_eq!(decode_hex("00010f10aaff"), Some(bytes));
        assert_eq!(decode_hex("abc"), None);
        assert_eq!(decode_hex("zz"), None);
    }

    #[test]
    fn sync_frames_round_trip_through_yrs_codec() {
        let doc = Doc::new();
        let text = doc.get_or_insert_text("t");
        text.push(&mut doc.transact_mut(), "hello");
        let update = doc
            .transact()
            .encode_state_as_update_v1(&StateVector::default());
        let frame = encode_frame(&Message::Sync(SyncMessage::Update(update.clone())));
        match decode_frame(&frame).unwrap() {
            Message::Sync(SyncMessage::Update(decoded)) => assert_eq!(decoded, update),
            other => panic!("unexpected message {other:?}"),
        }
        let other = Doc::new();
        other
            .transact_mut()
            .apply_update(Update::decode_v1(&update).unwrap())
            .unwrap();
        assert_eq!(
            other.get_or_insert_text("t").get_string(&other.transact()),
            "hello"
        );
    }

    #[tokio::test]
    async fn load_and_unload_if_idle_never_attach_peer_to_unloaded_entry() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        // `join` starts a poller that can still have a request in flight when the
        // test ends; a pooled server would hand it to the next test.
        let server = MockServer::builder().start().await;
        let share_id = "11111111-1111-4111-8111-111111111111";
        Mock::given(method("POST"))
            .and(path("/rest/v1/rpc/read_session_share_live_document"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!([{
                    "share_id": share_id,
                    "state_hex": null,
                    "compacted_through_seq": 0,
                    "updates": []
                }])),
            )
            .mount(&server)
            .await;

        let state = AppState::new(
            crate::SyncConfig::new(server.uri(), "anon-key", "service-role-key").unwrap(),
        );
        let docs = LiveDocs::default();

        // Simulate the race where an idle entry is unloaded after `load()` drops
        // the map lock and before `join()` locks `live.inner`.
        let stale = docs.load(&state, share_id).await.unwrap();
        assert!(docs.unload_if_idle(&stale).await);

        let (tx1, _rx1) = mpsc::channel(PEER_OUTBOUND_CAPACITY);
        let returned_tx = match stale.try_attach_peer(LiveCapability::Editor, tx1).await {
            AttachOutcome::Unloaded(tx) => tx,
            AttachOutcome::Attached { .. } => {
                panic!("must never attach a peer to an unloaded LiveDoc entry")
            }
        };

        // Joining reloads a fresh Active entry and shares it across concurrent peers.
        let (live_a, peer_a, _, _) = docs
            .join(&state, share_id, LiveCapability::Editor, returned_tx)
            .await
            .unwrap();
        assert!(!Arc::ptr_eq(&stale, &live_a));
        assert!(!docs.unload_if_idle(&live_a).await);

        let (tx2, _rx2) = mpsc::channel(PEER_OUTBOUND_CAPACITY);
        let (live_b, peer_b, _, _) = docs
            .join(&state, share_id, LiveCapability::Editor, tx2)
            .await
            .unwrap();
        assert!(Arc::ptr_eq(&live_a, &live_b));

        docs.leave(&live_a, peer_a).await;
        docs.leave(&live_b, peer_b).await;
        assert!(docs.unload_if_idle(&live_a).await);
    }

    #[tokio::test]
    async fn losing_seed_queues_reset_atomically_under_lock_and_disconnects_when_queue_full() {
        let share_id = "11111111-1111-4111-8111-111111111111";
        let seeded_doc = Doc::new();
        seeded_doc
            .get_or_insert_text("body")
            .push(&mut seeded_doc.transact_mut(), "winner");

        let (tx_full, mut rx_full) = mpsc::channel(2);
        let (tx_ok, mut rx_ok) = mpsc::channel(4);
        // Leave only 1 free slot in `tx_full` so Reset + SyncStep2 (2 frames) cannot both fit.
        tx_full
            .try_send(Outbound::Binary(vec![0]))
            .expect("prefill 1 of 2 slots");

        let live = Arc::new(LiveDoc {
            share_id: share_id.to_string(),
            inner: Mutex::new(LiveDocInner {
                lifecycle: EntryLifecycle::Active,
                poller: PollerState::Stopped,
                seed_state: SeedState::Seeded(SeededState {
                    polled_through: 1,
                    compacted_through: 0,
                    updates_since_compaction: 1,
                    compaction: CompactionState::Idle,
                }),
                doc: seeded_doc,
                peers: HashMap::from([
                    (
                        1,
                        PeerState {
                            sender: tx_full,
                            seed_state: PeerSeedState::AwaitingSeed,
                        },
                    ),
                    (
                        2,
                        PeerState {
                            sender: tx_ok,
                            seed_state: PeerSeedState::AwaitingSeed,
                        },
                    ),
                ]),
                next_peer: 3,
            }),
        });

        let state = AppState::new(
            crate::SyncConfig::new("http://127.0.0.1:1", "anon-key", "service-role-key").unwrap(),
        );
        let docs = LiveDocs::default();

        let loser = Doc::new();
        loser
            .get_or_insert_text("body")
            .push(&mut loser.transact_mut(), "loser");
        let loser_frame = encode_frame(&Message::Sync(SyncMessage::Update(
            loser
                .transact()
                .encode_state_as_update_v1(&StateVector::default()),
        )));

        // Peer 1 cannot accept both Reset and SyncStep2: disconnect without enqueuing a partial Reset.
        let outcome_full = docs
            .handle_frame(
                &state,
                &live,
                1,
                "bob-full",
                LiveCapability::Editor,
                &loser_frame,
            )
            .await
            .unwrap();
        assert_eq!(outcome_full, FrameOutcome::Disconnect);
        assert!(!live.inner.lock().await.peers.contains_key(&1));
        assert_eq!(rx_full.try_recv().unwrap(), Outbound::Binary(vec![0]));
        assert!(rx_full.try_recv().is_err());

        // Peer 2 accepts both Reset and SyncStep2 before handle_frame releases `live.inner`,
        // so any subsequent edit broadcasts AFTER the reset snapshot rather than before it.
        let outcome_ok = docs
            .handle_frame(
                &state,
                &live,
                2,
                "bob-ok",
                LiveCapability::Editor,
                &loser_frame,
            )
            .await
            .unwrap();
        assert_eq!(outcome_ok, FrameOutcome::Continue);

        // Apply a subsequent edit under `live.inner` and broadcast it.
        {
            let mut inner = live.inner.lock().await;
            let before = inner.doc.transact().state_vector();
            inner
                .doc
                .get_or_insert_text("body")
                .push(&mut inner.doc.transact_mut(), " + next");
            let diff = inner.doc.transact().encode_diff_v1(&before);
            let frame = encode_frame(&Message::Sync(SyncMessage::Update(diff)));
            inner.broadcast(None, &frame);
        }

        // Peer 2 observes [Reset, SyncStep2("winner"), Update(" + next")] in strict order.
        let reset = rx_ok.try_recv().unwrap();
        assert_eq!(
            reset,
            Outbound::Control(control_frame(&ControlMessage::Reset))
        );
        let snapshot = match rx_ok.try_recv().unwrap() {
            Outbound::Binary(bytes) => bytes,
            other => panic!("expected SyncStep2 snapshot after Reset, got {other:?}"),
        };
        let next_edit = match rx_ok.try_recv().unwrap() {
            Outbound::Binary(bytes) => bytes,
            other => panic!("expected subsequent edit after snapshot, got {other:?}"),
        };
        let fresh = Doc::new();
        match decode_frame(&snapshot).unwrap() {
            Message::Sync(SyncMessage::SyncStep2(update)) => fresh
                .transact_mut()
                .apply_update(Update::decode_v1(&update).unwrap())
                .unwrap(),
            other => panic!("unexpected snapshot message {other:?}"),
        }
        match decode_frame(&next_edit).unwrap() {
            Message::Sync(SyncMessage::Update(update)) => fresh
                .transact_mut()
                .apply_update(Update::decode_v1(&update).unwrap())
                .unwrap(),
            other => panic!("unexpected edit message {other:?}"),
        }
        assert_eq!(
            fresh
                .get_or_insert_text("body")
                .get_string(&fresh.transact()),
            "winner + next"
        );
    }

    #[tokio::test]
    async fn failed_compaction_preserves_pending_update_count_for_retry() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

        struct FailOnceCompact {
            attempts: Arc<AtomicUsize>,
            share_id: String,
        }

        impl Respond for FailOnceCompact {
            fn respond(&self, request: &Request) -> ResponseTemplate {
                let attempt = self.attempts.fetch_add(1, Ordering::SeqCst);
                if attempt == 0 {
                    return ResponseTemplate::new(503);
                }
                let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
                let through = body["p_through_seq"].as_i64().unwrap();
                ResponseTemplate::new(200).set_body_json(serde_json::json!([{
                    "share_id": self.share_id,
                    "compacted_through_seq": through
                }]))
            }
        }

        let server = MockServer::start().await;
        let share_id = "11111111-1111-4111-8111-111111111111";
        let attempts = Arc::new(AtomicUsize::new(0));
        Mock::given(method("POST"))
            .and(path("/rest/v1/rpc/compact_session_share_live_document"))
            .respond_with(FailOnceCompact {
                attempts: Arc::clone(&attempts),
                share_id: share_id.to_string(),
            })
            .mount(&server)
            .await;

        let doc = Doc::new();
        doc.get_or_insert_text("body")
            .push(&mut doc.transact_mut(), "content");
        let live = Arc::new(LiveDoc {
            share_id: share_id.to_string(),
            inner: Mutex::new(LiveDocInner {
                lifecycle: EntryLifecycle::Active,
                poller: PollerState::Stopped,
                seed_state: SeedState::Seeded(SeededState {
                    polled_through: i64::from(COMPACT_AFTER_UPDATES),
                    compacted_through: 0,
                    updates_since_compaction: COMPACT_AFTER_UPDATES,
                    compaction: CompactionState::Idle,
                }),
                doc,
                peers: HashMap::new(),
                next_peer: 1,
            }),
        });

        let state = AppState::new(
            crate::SyncConfig::new(server.uri(), "anon-key", "service-role-key").unwrap(),
        );
        let docs = LiveDocs::default();

        assert!(docs.maybe_compact(&state, &live).await.is_err());
        assert_eq!(attempts.load(Ordering::SeqCst), 1);

        // Retry still meets the threshold after a failed compaction, then clears it on success.
        docs.maybe_compact(&state, &live).await.unwrap();
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        docs.maybe_compact(&state, &live).await.unwrap();
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
    }
}
