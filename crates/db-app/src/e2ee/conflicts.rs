use std::collections::BTreeMap;

use serde::Serialize;
use serde_json::Value;
use sqlx::{Sqlite, SqlitePool, Transaction};

use super::chunks::{
    ChunkPart, chunk_size_for, join_chunks, parse_array, parse_chunk_field, split_chunks,
};
use super::library::LibraryIdentity;
use super::replica_apply::field_keeps_conflict_copies;
use super::replica_storage::{read_column, read_field, table_columns, update_field};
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
/// device moved out of \`workspace_id\` never write into either home; values
/// edited after the move are kept as conflicts on the moved note instead.
/// \`None\` when the row was not moved away.
pub(super) async fn keep_edits_to_moved_row(
    transaction: &mut Transaction<'_, Sqlite>,
    workspace_id: &str,
    table: &str,
    row_id: &str,
    records: &[DecryptedRecord],
) -> E2eeReplicaResult<Option<u64>> {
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
    let row_id = identity.local_row_id(table, row_id);
    let Some((home, owner, moved_at_ms)): Option<(String, String, i64)> =
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT row.workspace_id,
               COALESCE((SELECT owner_user_id FROM sessions WHERE id = row.{session_column}), ''),
               CAST((julianday(moved.created_at) - 2440587.5) * 86400000 AS INTEGER)
             FROM {table} AS row
             JOIN note_home_moves AS moved ON moved.session_id = row.{session_column}
             WHERE row.id = ?1 AND row.workspace_id != ?2 AND moved.from_workspace_id = ?2
             ORDER BY moved.created_at DESC LIMIT 1"
        )))
        .bind(row_id)
        .bind(&identity.local_workspace_id)
        .fetch_optional(&mut **transaction)
        .await?
    else {
        return Ok(None);
    };
    let mut recorded = 0;
    let mut chunked = BTreeMap::<&str, Vec<&DecryptedRecord>>::new();
    for record in records {
        let field = &record.field;
        // An edit without a time can't be placed before the move, so it's kept.
        let edited_after_move = field.edited_at_ms.is_none_or(|edited_at_ms| {
            i64::try_from(edited_at_ms).unwrap_or(i64::MAX) > moved_at_ms
        });
        if field.field == ROW_MANIFEST_FIELD || field.deleted || !edited_after_move {
            continue;
        }
        if let Some((column, _)) = parse_chunk_field(table, &field.field) {
            chunked.entry(column).or_default().push(record);
            continue;
        }
        if !field_keeps_conflict_copies(&field.field) {
            continue;
        }
        let value = identity.to_local(table, &field.field, field.value.clone());
        let value =
            relink_into_home(transaction, table, &field.field, value, &home, &owner).await?;
        recorded += keep_moved_edit(
            transaction,
            &home,
            table,
            row_id,
            &field.field,
            &[record],
            value,
        )
        .await?;
    }
    for (column, records) in chunked {
        let value = with_edited_chunks(transaction, &home, table, row_id, column, &records).await?;
        recorded +=
            keep_moved_edit(transaction, &home, table, row_id, column, &records, value).await?;
    }
    Ok(Some(recorded))
}

/// The move relinked the note's contacts and tags to their copies in its new
/// home, so a relationship edited in the old home is relinked the same way.
/// The owner's own human is shared by every home.
async fn relink_into_home(
    transaction: &mut Transaction<'_, Sqlite>,
    table: &str,
    field: &str,
    value: Value,
    home: &str,
    owner: &str,
) -> E2eeReplicaResult<Value> {
    let (linked_table, match_column) = match (table, field) {
        ("session_participants", "human_id") | ("action_items", "assignee_human_id") => {
            ("humans", "email")
        }
        ("session_tags", "tag_id") => ("tags", "name"),
        _ => return Ok(value),
    };
    let Some(linked_id) = value.as_str().filter(|id| !id.is_empty() && *id != owner) else {
        return Ok(value);
    };
    let copy =
        crate::note_homes::copy_into_home(transaction, linked_table, match_column, linked_id, home)
            .await?;
    Ok(copy.map_or(value, Value::from))
}

/// The moved row's chunked column with the edited chunks in place of its own.
async fn with_edited_chunks(
    transaction: &mut Transaction<'_, Sqlite>,
    home: &str,
    table: &str,
    row_id: &str,
    column: &str,
    records: &[&DecryptedRecord],
) -> E2eeReplicaResult<Value> {
    let chunk_size = chunk_size_for(table, column).unwrap_or(1);
    let mut chunks = read_column(transaction, table, home, row_id, column)
        .await?
        .as_ref()
        .and_then(parse_array)
        .map(|items| split_chunks(&items, chunk_size))
        .unwrap_or_default();
    let mut count = None;
    for record in records {
        match parse_chunk_field(table, &record.field.field) {
            Some((_, ChunkPart::Count)) => {
                count = record
                    .field
                    .value
                    .as_u64()
                    .map(|count| count.min(1 << 20) as usize);
            }
            Some((_, ChunkPart::Index(index))) if index < 1 << 20 => {
                if chunks.len() <= index {
                    chunks.resize(index + 1, Vec::new());
                }
                chunks[index] = record.field.value.as_array().cloned().unwrap_or_default();
            }
            _ => {}
        }
    }
    if let Some(count) = count {
        chunks.resize(count, Vec::new());
    }
    Ok(join_chunks(&chunks))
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
