use std::{collections::BTreeMap, sync::Mutex};

use sqlx::{QueryBuilder, Sqlite, SqliteConnection};

struct PendingDeletions {
    holds: BTreeMap<String, usize>,
    withheld_rows: BTreeMap<String, BTreeMap<String, i64>>,
    epoch: u64,
}

static PENDING_DELETIONS: Mutex<PendingDeletions> = Mutex::new(PendingDeletions {
    holds: BTreeMap::new(),
    withheld_rows: BTreeMap::new(),
    epoch: 0,
});

fn pending_deletions() -> std::sync::MutexGuard<'static, PendingDeletions> {
    PENDING_DELETIONS
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
}

pub struct PendingDeletionHold(String);

impl PendingDeletionHold {
    pub fn acquire(session_id: &str) -> Self {
        let mut state = pending_deletions();
        state.epoch = state.epoch.wrapping_add(1);
        *state.holds.entry(session_id.to_owned()).or_insert(0) += 1;
        Self(session_id.to_owned())
    }
}

impl Drop for PendingDeletionHold {
    fn drop(&mut self) {
        let mut state = pending_deletions();
        state.epoch = state.epoch.wrapping_add(1);
        if let Some(count) = state.holds.get_mut(&self.0) {
            *count -= 1;
            if *count == 0 {
                state.holds.remove(&self.0);
                state.withheld_rows.remove(&self.0);
            }
        }
    }
}

pub fn pending_deletion_epoch(session_id: &str) -> Option<u64> {
    let state = pending_deletions();
    (!state.holds.contains_key(session_id)).then_some(state.epoch)
}

pub(crate) fn is_deletion_field(field: &str) -> bool {
    matches!(field, "deleted_at" | "deletion_context" | "updated_at")
}

pub(crate) struct HeldRow {
    session_id: String,
    key: String,
}

impl HeldRow {
    pub(crate) async fn find(
        connection: &mut SqliteConnection,
        table: &str,
        row_id: &str,
    ) -> Result<Option<Self>, sqlx::Error> {
        if pending_deletions().holds.is_empty() {
            return Ok(None);
        }
        let session_id = match table {
            "sessions" => Some(row_id.to_owned()),
            "session_documents"
            | "transcripts"
            | "session_attachments"
            | "session_participants"
            | "session_tags"
            | "action_items" => {
                sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                    "SELECT session_id FROM {table} WHERE id = ?"
                )))
                .bind(row_id)
                .fetch_optional(connection)
                .await?
            }
            _ => None,
        };
        Ok(session_id
            .filter(|id| pending_deletions().holds.contains_key(id))
            .map(|session_id| Self {
                session_id,
                key: format!("{table}/{row_id}"),
            }))
    }

    pub(crate) fn withhold(self, workspace_id: &str, generation: i64) {
        let mut state = pending_deletions();
        if state.holds.contains_key(&self.session_id) {
            state
                .withheld_rows
                .entry(self.session_id)
                .or_default()
                .insert(format!("{workspace_id}/{}", self.key), generation);
        }
    }
}

pub(crate) fn push_withheld_exclusion(query: &mut QueryBuilder<Sqlite>) {
    let withheld: serde_json::Value = pending_deletions()
        .withheld_rows
        .values()
        .flatten()
        .map(|(row, generation)| format!("{row}/{generation}"))
        .collect();
    query
        .push(" AND dirty.workspace_id || '/' || dirty.table_name || '/' || dirty.row_id || '/' || dirty.generation NOT IN (SELECT value FROM json_each(")
        .push_bind(withheld.to_string())
        .push("))");
}
