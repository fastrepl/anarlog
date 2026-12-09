use std::collections::{BTreeMap, HashSet};

use serde::Serialize;
use serde_json::Value;
use sqlx::{Sqlite, SqliteConnection, SqlitePool, Transaction};

use super::chunks::{ChunkPart, join_chunks, parse_chunk_field};
use super::library::LibraryIdentity;
use super::replica_apply::field_keeps_conflict_copies;
use super::replica_storage::{load_row_local_states, read_field, table_columns, update_field};
use super::{
    DecryptedRecord, E2EE_DOMAIN_TABLES, E2eeReplicaError, E2eeReplicaResult, ROW_MANIFEST_FIELD,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ConflictLoser {
    Local,
    Remote,
}

impl ConflictLoser {
    fn as_str(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Remote => "remote",
        }
    }
}

pub(super) struct ConflictCopy<'a> {
    pub id: String,
    pub workspace_id: &'a str,
    pub table_name: &'a str,
    pub row_id: &'a str,
    pub field_name: &'a str,
    pub lost_side: ConflictLoser,
    pub writer_id: &'a str,
    pub revision: i64,
    pub edited_at_ms: Option<i64>,
    pub value: &'a Value,
}

/// Keeps the value that lost a concurrent edit. Ids are derived from the
/// losing version so a conflict re-evaluated on a later sync round is not
/// recorded twice.
pub(super) async fn record_conflict(
    transaction: &mut Transaction<'_, Sqlite>,
    copy: &ConflictCopy<'_>,
) -> E2eeReplicaResult<bool> {
    let value_json =
        serde_json::to_string(copy.value).map_err(|_| E2eeReplicaError::UnsupportedValue)?;
    let inserted = sqlx::query(
        "INSERT INTO e2ee_field_conflicts (
           id, workspace_id, table_name, row_id, field_name, lost_side,
           writer_id, revision, edited_at_ms, value_json
         ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT(id) DO NOTHING",
    )
    .bind(&copy.id)
    .bind(copy.workspace_id)
    .bind(copy.table_name)
    .bind(copy.row_id)
    .bind(copy.field_name)
    .bind(copy.lost_side.as_str())
    .bind(copy.writer_id)
    .bind(copy.revision)
    .bind(copy.edited_at_ms)
    .bind(value_json)
    .execute(&mut **transaction)
    .await?
    .rows_affected();
    Ok(inserted > 0)
}

/// A note moved to another home leaves tombstones in the old one, but another
/// device can still edit it there before they arrive. Records for a row this
/// device moved out of `workspace_id` never write into either home; versions
/// this device hadn't seen are kept as conflicts on the moved note instead.
/// `None` when the row was not moved away.
pub(super) async fn keep_edits_to_moved_row(
    transaction: &mut Transaction<'_, Sqlite>,
    workspace_id: &str,
    table: &str,
    row_id: &str,
    records: &[DecryptedRecord],
    pending: &[(String, i64)],
) -> E2eeReplicaResult<Option<MovedRowEdits>> {
    let session_column = match table {
        "sessions" => "id",
        "action_items"
        | "session_attachments"
        | "session_documents"
        | "session_participants"
        | "session_tags"
        | "transcripts" => "session_id",
        _ => return Ok(None),
    };
    let identity = LibraryIdentity::load(&mut **transaction, workspace_id).await?;
    let local_row_id = identity.local_row_id(table, row_id);
    let Some((home, owner)): Option<(String, String)> =
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT row.workspace_id,
               COALESCE((SELECT owner_user_id FROM sessions WHERE id = row.{session_column}), '')
             FROM {table} AS row
             WHERE row.id = ?1 AND row.workspace_id != ?2
               AND EXISTS(SELECT 1 FROM note_home_moves
                          WHERE session_id = row.{session_column} AND from_workspace_id = ?2)"
        )))
        .bind(local_row_id)
        .bind(&identity.local_workspace_id)
        .fetch_optional(&mut **transaction)
        .await?
    else {
        return Ok(None);
    };
    // A version is new when it arrived in this round and isn't the one this
    // device already holds. Writer clocks can't say whether it was seen.
    let states = load_row_local_states(transaction, workspace_id, table, row_id).await?;
    let arrived = pending
        .iter()
        .map(|(record_id, _)| record_id.as_str())
        .collect::<HashSet<_>>();
    let is_new = |record: &DecryptedRecord| {
        arrived.contains(record.record_id.as_str())
            && states
                .get(&record.record_id)
                .is_none_or(|state| state.payload_hash != record.payload_hash)
    };
    let mut edits = MovedRowEdits::default();
    let mut chunked = BTreeMap::<&str, Vec<&DecryptedRecord>>::new();
    for record in records {
        let field = &record.field;
        if field.field == ROW_MANIFEST_FIELD || field.deleted {
            continue;
        }
        if let Some((column, _)) = parse_chunk_field(table, &field.field) {
            chunked.entry(column).or_default().push(record);
            continue;
        }
        if !is_new(record) || !field_keeps_conflict_copies(&field.field) {
            continue;
        }
        let value = identity.to_local(table, &field.field, field.value.clone());
        let value = crate::note_homes::relink_into_home(
            transaction,
            table,
            &field.field,
            value,
            &home,
            &owner,
        )
        .await?;
        edits.recorded += keep_moved_edit(
            transaction,
            &home,
            table,
            local_row_id,
            &field.field,
            &[record],
            value,
        )
        .await?;
    }
    for (column, column_records) in chunked {
        let new_records = column_records
            .iter()
            .copied()
            .filter(|record| is_new(record))
            .collect::<Vec<_>>();
        if new_records.is_empty() {
            continue;
        }
        let Some(value) = old_home_chunked_value(table, &column_records) else {
            edits.deferred.extend(
                column_records
                    .iter()
                    .filter(|record| arrived.contains(record.record_id.as_str()))
                    .map(|record| record.record_id.clone()),
            );
            continue;
        };
        edits.recorded += keep_moved_edit(
            transaction,
            &home,
            table,
            local_row_id,
            column,
            &new_records,
            value,
        )
        .await?;
    }
    Ok(Some(edits))
}

/// A conflict value in this device's own ids, as restoring it in
/// `workspace_id` would write it.
pub(crate) async fn local_conflict_value(
    conn: &mut SqliteConnection,
    workspace_id: &str,
    table: &str,
    field: &str,
    value: Value,
) -> sqlx::Result<Value> {
    Ok(LibraryIdentity::load(&mut *conn, workspace_id)
        .await?
        .to_local(table, field, value))
}

#[derive(Debug, Default)]
pub(super) struct MovedRowEdits {
    pub recorded: u64,
    /// Chunk records held back until the rest of their column arrives.
    pub deferred: Vec<String>,
}

/// The old home's whole column as the other device left it, or `None` while
/// a chunk its count names hasn't arrived.
fn old_home_chunked_value(table: &str, records: &[&DecryptedRecord]) -> Option<Value> {
    let count =
        records.iter().find_map(
            |record| match parse_chunk_field(table, &record.field.field) {
                Some((_, ChunkPart::Count)) => record.field.value.as_u64(),
                _ => None,
            },
        )?;
    let count = usize::try_from(count).ok()?;
    // Chunks at or past the count were retired by a shorter transcript.
    let mut chunks = BTreeMap::new();
    for record in records {
        if let Some((_, ChunkPart::Index(index))) = parse_chunk_field(table, &record.field.field)
            && index < count
        {
            chunks.insert(index, record.field.value.as_array()?.clone());
        }
    }
    let chunks = (0..count)
        .map(|index| chunks.remove(&index))
        .collect::<Option<Vec<_>>>()?;
    Some(join_chunks(&chunks))
}

async fn keep_moved_edit(
    transaction: &mut Transaction<'_, Sqlite>,
    home: &str,
    table: &str,
    row_id: &str,
    field_name: &str,
    records: &[&DecryptedRecord],
    value: Value,
) -> E2eeReplicaResult<u64> {
    let Some(latest) = records
        .iter()
        .max_by_key(|record| (record.field.edited_at_ms, record.field.revision))
    else {
        return Ok(0);
    };
    if read_field(transaction, table, home, row_id, field_name).await? == Some(value.clone()) {
        return Ok(0);
    }
    let mut versions = records
        .iter()
        .map(|record| format!("{}:{}", record.record_id, record.payload_hash))
        .collect::<Vec<_>>();
    versions.sort_unstable();
    let id = match versions.as_slice() {
        [version] => version.clone(),
        versions => anlg_e2ee::payload_hash(&versions.join("\n")),
    };
    let kept = record_conflict(
        transaction,
        &ConflictCopy {
            id,
            workspace_id: home,
            table_name: table,
            row_id,
            field_name,
            lost_side: ConflictLoser::Remote,
            writer_id: &latest.field.writer_id,
            revision: i64::try_from(latest.field.revision)
                .map_err(|_| E2eeReplicaError::InvalidRow)?,
            edited_at_ms: latest
                .field
                .edited_at_ms
                .map(|ms| i64::try_from(ms).unwrap_or(i64::MAX)),
            value: &value,
        },
    )
    .await?;
    Ok(u64::from(kept))
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, sqlx::FromRow)]
#[serde(rename_all = "camelCase")]
pub struct E2eeFieldConflict {
    pub id: String,
    pub workspace_id: String,
    pub table_name: String,
    pub row_id: String,
    pub field_name: String,
    pub lost_side: String,
    pub writer_id: String,
    pub revision: i64,
    pub edited_at_ms: Option<i64>,
    pub value_json: String,
    pub created_at: String,
    pub resolved_at: Option<String>,
}

pub async fn list_e2ee_field_conflicts(
    pool: &SqlitePool,
    table_name: &str,
    row_id: &str,
    include_resolved: bool,
) -> sqlx::Result<Vec<E2eeFieldConflict>> {
    sqlx::query_as(
        "SELECT id, workspace_id, table_name, row_id, field_name, lost_side,
                writer_id, revision, edited_at_ms, value_json, created_at, resolved_at
         FROM e2ee_field_conflicts
         WHERE table_name = ? AND row_id = ? AND (? OR resolved_at IS NULL)
         ORDER BY created_at DESC, id",
    )
    .bind(table_name)
    .bind(row_id)
    .bind(include_resolved)
    .fetch_all(pool)
    .await
}

pub async fn unresolved_e2ee_field_conflict_count(pool: &SqlitePool) -> sqlx::Result<i64> {
    sqlx::query_scalar("SELECT COUNT(*) FROM e2ee_field_conflicts WHERE resolved_at IS NULL")
        .fetch_one(pool)
        .await
}

pub async fn resolve_e2ee_field_conflict(pool: &SqlitePool, id: &str) -> sqlx::Result<bool> {
    let updated = sqlx::query(
        "UPDATE e2ee_field_conflicts
         SET resolved_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
         WHERE id = ? AND resolved_at IS NULL",
    )
    .bind(id)
    .execute(pool)
    .await?
    .rows_affected();
    Ok(updated > 0)
}

/// Writes the losing value back as a fresh local edit. It syncs like any other
/// local write, so it wins on every device with the current edit time.
pub async fn restore_e2ee_field_conflict(pool: &SqlitePool, id: &str) -> E2eeReplicaResult<bool> {
    let Some(conflict): Option<E2eeFieldConflict> = sqlx::query_as(
        "SELECT id, workspace_id, table_name, row_id, field_name, lost_side,
                writer_id, revision, edited_at_ms, value_json, created_at, resolved_at
         FROM e2ee_field_conflicts
         WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?
    else {
        return Ok(false);
    };
    if !E2EE_DOMAIN_TABLES.contains(&conflict.table_name.as_str()) {
        return Err(E2eeReplicaError::InvalidField);
    }
    let columns = table_columns(pool, &conflict.table_name).await?;
    if matches!(conflict.field_name.as_str(), "id" | "workspace_id")
        || !columns.contains(&conflict.field_name)
    {
        return Err(E2eeReplicaError::InvalidField);
    }
    let value: Value =
        serde_json::from_str(&conflict.value_json).map_err(|_| E2eeReplicaError::InvalidRow)?;

    let mut transaction = pool.begin_with("BEGIN IMMEDIATE").await?;
    update_field(
        &mut transaction,
        &conflict.table_name,
        &conflict.workspace_id,
        &conflict.row_id,
        &conflict.field_name,
        &value,
    )
    .await?;
    sqlx::query(
        "UPDATE e2ee_field_conflicts
         SET resolved_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
         WHERE id = ?",
    )
    .bind(id)
    .execute(&mut *transaction)
    .await?;
    transaction.commit().await?;
    Ok(true)
}
