use super::*;

#[test]
fn attachment_local_state_is_plain_and_excluded_from_cloudsync() {
    let migration = APP_MIGRATION_STEPS
        .iter()
        .find(|step| step.id == "20260717140000_attachment_local_state")
        .unwrap();

    assert_eq!(migration.scope, anlg_db_migrate::MigrationScope::Plain);
    assert!(
        !cloudsync_table_registry()
            .iter()
            .any(|table| table.table_name == "attachment_local_state")
    );
    assert!(!E2EE_DOMAIN_TABLES.contains(&"attachment_local_state"));
    assert!(!cloudsync_alter_guard_required("attachment_local_state"));
}

#[test]
fn attachment_transfer_jobs_are_plain_and_excluded_from_cloudsync() {
    let migration = APP_MIGRATION_STEPS
        .iter()
        .find(|step| step.id == "20260717150000_attachment_transfer_jobs")
        .unwrap();

    assert_eq!(migration.scope, anlg_db_migrate::MigrationScope::Plain);
    assert!(
        !cloudsync_table_registry()
            .iter()
            .any(|table| table.table_name == "attachment_transfer_jobs")
    );
    assert!(!E2EE_DOMAIN_TABLES.contains(&"attachment_transfer_jobs"));
    assert!(!cloudsync_alter_guard_required("attachment_transfer_jobs"));
}

#[test]
fn attachment_transfer_jobs_migration_checksums_are_pinned() {
    assert_eq!(
        checksum_hex(&migration_checksum(&legacy_attachment_transfer_jobs_sql())),
        LEGACY_ATTACHMENT_TRANSFER_JOBS_CHECKSUM
    );
    assert_eq!(
        checksum_hex(&migration_checksum(include_str!(
            "../../migrations/20260717150000_attachment_transfer_jobs.sql"
        ))),
        CURRENT_ATTACHMENT_TRANSFER_JOBS_CHECKSUM
    );
    assert_ne!(
        normalize_schema_sql("WHERE direction = 'delete'"),
        normalize_schema_sql("WHERE direction = 'DELETE'")
    );
}

#[tokio::test]
async fn repairs_known_attachment_transfer_job_indexes_without_dropping_jobs() {
    let db = Db::connect_memory_plain().await.unwrap();
    anlg_db_migrate::migrate(&db, schema_with_legacy_attachment_transfer_jobs())
        .await
        .unwrap();
    assert_eq!(
        attachment_transfer_jobs_schema_checksum_for_test(&db).await,
        LEGACY_ATTACHMENT_TRANSFER_JOBS_SCHEMA_CHECKSUM
    );
    sqlx::query(
        "INSERT INTO attachment_transfer_jobs (
                id, attachment_id, session_id, workspace_id, direction,
                expected_sha256, expected_size_bytes, ciphertext_sha256,
                ciphertext_size_bytes, remote_object_id, object_key, cache_id,
                phase, attempt_count, next_attempt_at, last_attempt_at,
                last_error, created_at, updated_at, completed_at
             ) VALUES (
                'job-1', 'attachment-1', 'session-1', 'workspace-1', 'upload',
                'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa',
                42,
                'cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc',
                99, 'object-1', 'objects/object-1', 'cache-1', 'completed', 2,
                '2026-07-17T01:00:00.000Z', '2026-07-17T00:30:00.000Z',
                'previous retry', '2026-07-17T00:00:00.000Z',
                '2026-07-17T00:45:00.000Z', '2026-07-17T00:45:00.000Z'
             )",
    )
    .execute(db.pool())
    .await
    .unwrap();
    let row_snapshot_sql = "SELECT json_object(
            'id', id,
            'attachment_id', attachment_id,
            'session_id', session_id,
            'workspace_id', workspace_id,
            'direction', direction,
            'expected_sha256', expected_sha256,
            'expected_size_bytes', expected_size_bytes,
            'ciphertext_sha256', ciphertext_sha256,
            'ciphertext_size_bytes', ciphertext_size_bytes,
            'remote_object_id', remote_object_id,
            'object_key', object_key,
            'cache_id', cache_id,
            'phase', phase,
            'attempt_count', attempt_count,
            'next_attempt_at', next_attempt_at,
            'last_attempt_at', last_attempt_at,
            'last_error', last_error,
            'created_at', created_at,
            'updated_at', updated_at,
            'completed_at', completed_at
         ) FROM attachment_transfer_jobs WHERE id = 'job-1'";
    let row_before: String = sqlx::query_scalar(row_snapshot_sql)
        .fetch_one(db.pool())
        .await
        .unwrap();

    prepare_schema(&db).await.unwrap();
    prepare_schema(&db).await.unwrap();

    let checksum: String = sqlx::query_scalar(
        "SELECT lower(hex(checksum))
             FROM _sqlx_migrations WHERE version = ?",
    )
    .bind(ATTACHMENT_TRANSFER_JOBS_MIGRATION_VERSION)
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(checksum, CURRENT_ATTACHMENT_TRANSFER_JOBS_CHECKSUM);
    assert_eq!(
        attachment_transfer_jobs_schema_checksum_for_test(&db).await,
        CURRENT_ATTACHMENT_TRANSFER_JOBS_SCHEMA_CHECKSUM
    );
    let row_after: String = sqlx::query_scalar(row_snapshot_sql)
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert_eq!(row_after, row_before);

    sqlx::query(
        "INSERT INTO attachment_transfer_jobs (
                id, attachment_id, session_id, workspace_id, direction,
                expected_sha256, remote_object_id
             ) VALUES (
                'job-2', 'attachment-2', 'session-1', 'workspace-1', 'upload',
                'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb',
                'object-1'
             )",
    )
    .execute(db.pool())
    .await
    .unwrap();
    let jobs: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM attachment_transfer_jobs")
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert_eq!(jobs, 2);
}

#[tokio::test]
async fn unknown_attachment_transfer_jobs_checksum_fails_without_mutation() {
    let db = test_db().await;
    let original_index_sql: String = sqlx::query_scalar(
        "SELECT sql FROM sqlite_master
             WHERE type = 'index'
               AND name = 'idx_attachment_transfer_jobs_upload_object_id'",
    )
    .fetch_one(db.pool())
    .await
    .unwrap();
    sqlx::query(
        "UPDATE _sqlx_migrations SET checksum = X'00'
             WHERE version = ?",
    )
    .bind(ATTACHMENT_TRANSFER_JOBS_MIGRATION_VERSION)
    .execute(db.pool())
    .await
    .unwrap();

    let error = prepare_schema(&db).await.unwrap_err();
    assert!(matches!(
        error,
        AppSchemaError::AttachmentTransferJobsRepair(
            "attachment-transfer jobs migration has an unknown checksum"
        )
    ));
    let index_sql: String = sqlx::query_scalar(
        "SELECT sql FROM sqlite_master
             WHERE type = 'index'
               AND name = 'idx_attachment_transfer_jobs_upload_object_id'",
    )
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(index_sql, original_index_sql);
    let checksum: Vec<u8> =
        sqlx::query_scalar("SELECT checksum FROM _sqlx_migrations WHERE version = ?")
            .bind(ATTACHMENT_TRANSFER_JOBS_MIGRATION_VERSION)
            .fetch_one(db.pool())
            .await
            .unwrap();
    assert_eq!(checksum, [0]);
}

#[tokio::test]
async fn legacy_attachment_transfer_checksum_rejects_a_changed_schema() {
    let db = Db::connect_memory_plain().await.unwrap();
    anlg_db_migrate::migrate(&db, schema_with_legacy_attachment_transfer_jobs())
        .await
        .unwrap();
    sqlx::raw_sql(
        "DROP INDEX idx_attachment_transfer_jobs_due;
             CREATE INDEX idx_attachment_transfer_jobs_due
             ON attachment_transfer_jobs(created_at, phase, next_attempt_at);",
    )
    .execute(db.pool())
    .await
    .unwrap();
    let changed_schema = attachment_transfer_jobs_schema_checksum_for_test(&db).await;

    let error = prepare_schema(&db).await.unwrap_err();
    assert!(matches!(
        error,
        AppSchemaError::AttachmentTransferJobsRepair(
            "attachment-transfer jobs migration has an unexpected schema"
        )
    ));
    assert_eq!(
        attachment_transfer_jobs_schema_checksum_for_test(&db).await,
        changed_schema
    );
    let checksum: String = sqlx::query_scalar(
        "SELECT lower(hex(checksum))
             FROM _sqlx_migrations WHERE version = ?",
    )
    .bind(ATTACHMENT_TRANSFER_JOBS_MIGRATION_VERSION)
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(checksum, LEGACY_ATTACHMENT_TRANSFER_JOBS_CHECKSUM);
}

#[tokio::test]
async fn legacy_attachment_transfer_checksum_rejects_current_indexes() {
    let db = test_db().await;
    sqlx::query(
            "UPDATE _sqlx_migrations
             SET checksum = X'FD846A54C653D8E737371A950747B442BBA2DA055566DBCD35907B36FE7829A3A09C81052346BB05100BA71BE552EFC0'
             WHERE version = ?",
        )
        .bind(ATTACHMENT_TRANSFER_JOBS_MIGRATION_VERSION)
        .execute(db.pool())
        .await
        .unwrap();

    let error = prepare_schema(&db).await.unwrap_err();
    assert!(matches!(
        error,
        AppSchemaError::AttachmentTransferJobsRepair(
            "attachment-transfer jobs migration has an unexpected schema"
        )
    ));
    assert_eq!(
        attachment_transfer_jobs_schema_checksum_for_test(&db).await,
        CURRENT_ATTACHMENT_TRANSFER_JOBS_SCHEMA_CHECKSUM
    );
}

#[tokio::test]
async fn attachment_transfer_job_index_repair_rolls_back_when_checksum_update_fails() {
    let db = Db::connect_memory_plain().await.unwrap();
    anlg_db_migrate::migrate(&db, schema_with_legacy_attachment_transfer_jobs())
        .await
        .unwrap();
    sqlx::raw_sql(
        "CREATE TRIGGER block_attachment_transfer_jobs_checksum_update
             BEFORE UPDATE OF checksum ON _sqlx_migrations
             WHEN OLD.version = 20260717150000
             BEGIN
               SELECT RAISE(ABORT, 'blocked checksum update');
             END;",
    )
    .execute(db.pool())
    .await
    .unwrap();

    let error = prepare_schema(&db).await.unwrap_err();
    assert!(matches!(error, AppSchemaError::Sqlx(_)));
    assert_eq!(
        attachment_transfer_jobs_schema_checksum_for_test(&db).await,
        LEGACY_ATTACHMENT_TRANSFER_JOBS_SCHEMA_CHECKSUM
    );
    let checksum: String = sqlx::query_scalar(
        "SELECT lower(hex(checksum))
             FROM _sqlx_migrations WHERE version = ?",
    )
    .bind(ATTACHMENT_TRANSFER_JOBS_MIGRATION_VERSION)
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(checksum, LEGACY_ATTACHMENT_TRANSFER_JOBS_CHECKSUM);
}

#[tokio::test]
async fn attachment_cloud_sync_intent_is_a_synced_additive_column() {
    let migration = APP_MIGRATION_STEPS
        .iter()
        .find(|step| step.id == "20260717170000_attachment_cloud_sync_intent")
        .unwrap();

    assert_eq!(
        migration.scope,
        anlg_db_migrate::MigrationScope::CloudsyncAlter {
            table_name: "session_attachments",
        }
    );

    let db = test_db().await;
    sqlx::query(
        "INSERT INTO session_attachments (id, workspace_id, session_id)
             VALUES ('attachment-intent', 'workspace-1', 'session-1')",
    )
    .execute(db.pool())
    .await
    .unwrap();
    let enabled: i64 = sqlx::query_scalar(
        "SELECT cloud_sync_enabled FROM session_attachments
             WHERE id = 'attachment-intent'",
    )
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(enabled, 0);

    let invalid = sqlx::query(
        "UPDATE session_attachments SET cloud_sync_enabled = 2
             WHERE id = 'attachment-intent'",
    )
    .execute(db.pool())
    .await;
    assert!(invalid.is_err());
}

#[test]
fn shared_attachment_cache_is_plain_and_excluded_from_cloudsync() {
    let migration = APP_MIGRATION_STEPS
        .iter()
        .find(|step| step.id == "20260717171000_shared_session_attachment_cache")
        .unwrap();

    assert_eq!(migration.scope, anlg_db_migrate::MigrationScope::Plain);
    assert!(
        !cloudsync_table_registry()
            .iter()
            .any(|table| table.table_name == "shared_session_attachment_cache")
    );
    assert!(!E2EE_DOMAIN_TABLES.contains(&"shared_session_attachment_cache"));
    assert!(!cloudsync_alter_guard_required(
        "shared_session_attachment_cache"
    ));
}

#[tokio::test]
async fn attachment_transfer_jobs_deduplicate_work_without_collapsing_old_objects() {
    let db = test_db().await;
    let insert = "INSERT INTO attachment_transfer_jobs (
            id,
            attachment_id,
            session_id,
            workspace_id,
            direction,
            expected_sha256,
            expected_size_bytes,
            remote_object_id,
            object_key
        ) VALUES (?, 'attachment-1', 'session-1', 'workspace-1', ?, ?, 42, ?, ?)";
    let sha256 = "a".repeat(64);

    sqlx::query(insert)
        .bind("upload-1")
        .bind("upload")
        .bind(&sha256)
        .bind("remote-object-1")
        .bind("")
        .execute(db.pool())
        .await
        .unwrap();

    let duplicate_upload = sqlx::query(insert)
        .bind("upload-2")
        .bind("upload")
        .bind(&sha256)
        .bind("remote-object-1")
        .bind("")
        .execute(db.pool())
        .await;
    assert!(duplicate_upload.is_err());

    let competing_download = sqlx::query(insert)
        .bind("download-1")
        .bind("download")
        .bind(&sha256)
        .bind("remote-object-1")
        .bind("private/current-object")
        .execute(db.pool())
        .await;
    assert!(competing_download.is_err());

    sqlx::query("UPDATE attachment_transfer_jobs SET phase = 'completed' WHERE id = 'upload-1'")
        .execute(db.pool())
        .await
        .unwrap();
    sqlx::query(insert)
        .bind("download-1")
        .bind("download")
        .bind(&sha256)
        .bind("remote-object-1")
        .bind("private/current-object")
        .execute(db.pool())
        .await
        .unwrap();
    sqlx::query("UPDATE attachment_transfer_jobs SET phase = 'completed' WHERE id = 'download-1'")
        .execute(db.pool())
        .await
        .unwrap();
    sqlx::query(insert)
        .bind("upload-2")
        .bind("upload")
        .bind(&sha256)
        .bind("remote-object-1")
        .bind("")
        .execute(db.pool())
        .await
        .unwrap();
    sqlx::query("UPDATE attachment_transfer_jobs SET phase = 'completed' WHERE id = 'upload-2'")
        .execute(db.pool())
        .await
        .unwrap();

    for (id, remote_object_id, object_key) in [
        ("delete-old-1", "remote-object-1", "private/old-object-1"),
        ("delete-old-2", "remote-object-2", "private/old-object-2"),
    ] {
        sqlx::query(insert)
            .bind(id)
            .bind("delete")
            .bind(&sha256)
            .bind(remote_object_id)
            .bind(object_key)
            .execute(db.pool())
            .await
            .unwrap();
    }

    let delete_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM attachment_transfer_jobs
             WHERE attachment_id = 'attachment-1' AND direction = 'delete'",
    )
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(delete_count, 2);

    let duplicate_delete = sqlx::query(insert)
        .bind("delete-old-1-again")
        .bind("delete")
        .bind(&sha256)
        .bind("remote-object-3")
        .bind("private/old-object-1")
        .execute(db.pool())
        .await;
    assert!(duplicate_delete.is_err());

    let duplicate_delete_object = sqlx::query(insert)
        .bind("delete-old-1-different-key")
        .bind("delete")
        .bind(&sha256)
        .bind("remote-object-1")
        .bind("private/other-key")
        .execute(db.pool())
        .await;
    assert!(duplicate_delete_object.is_err());

    sqlx::query(
        "UPDATE attachment_transfer_jobs SET phase = 'completed' WHERE id = 'delete-old-1'",
    )
    .execute(db.pool())
    .await
    .unwrap();
    sqlx::query(insert)
        .bind("delete-old-1-again")
        .bind("delete")
        .bind(&sha256)
        .bind("remote-object-1")
        .bind("private/old-object-1")
        .execute(db.pool())
        .await
        .unwrap();

    for (id, object_key) in [
        ("delete-by-key-1", "private/key-only-1"),
        ("delete-by-key-2", "private/key-only-2"),
    ] {
        sqlx::query(insert)
            .bind(id)
            .bind("delete")
            .bind(&sha256)
            .bind("")
            .bind(object_key)
            .execute(db.pool())
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn attachment_transfer_jobs_require_complete_ciphertext_metadata() {
    let db = test_db().await;
    let sha256 = "a".repeat(64);
    sqlx::query(
        "INSERT INTO attachment_transfer_jobs (
                id,
                attachment_id,
                session_id,
                workspace_id,
                direction,
                expected_sha256,
                expected_size_bytes
            ) VALUES ('upload-1', 'attachment-1', 'session-1', 'workspace-1', 'upload', ?, 42)",
    )
    .bind(&sha256)
    .execute(db.pool())
    .await
    .unwrap();

    let incomplete = sqlx::query(
        "UPDATE attachment_transfer_jobs
             SET ciphertext_sha256 = ?
             WHERE id = 'upload-1'",
    )
    .bind(&sha256)
    .execute(db.pool())
    .await;
    assert!(incomplete.is_err());

    sqlx::query(
        "UPDATE attachment_transfer_jobs
             SET ciphertext_sha256 = ?, ciphertext_size_bytes = 84
             WHERE id = 'upload-1'",
    )
    .bind(&sha256)
    .execute(db.pool())
    .await
    .unwrap();

    let oversized = sqlx::query(
        "UPDATE attachment_transfer_jobs
             SET ciphertext_size_bytes = 545259521
             WHERE id = 'upload-1'",
    )
    .execute(db.pool())
    .await;
    assert!(oversized.is_err());
}

#[tokio::test]
async fn set_attachment_cloud_sync_enabled_updates_flag_and_transfer_jobs() {
    let db = test_db().await;
    let sha256 = "a".repeat(64);

    sqlx::query(
        "INSERT INTO sessions (id, workspace_id, title)
         VALUES ('session-1', 'workspace-1', 'Meeting')",
    )
    .execute(db.pool())
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO session_attachments (
            id, workspace_id, session_id, filename, relative_path,
            content_type, size_bytes, sha256, storage_kind,
            cloud_object_key, cloud_sync_enabled, source_type, source_id
         ) VALUES
            ('att-local', 'workspace-1', 'session-1', 'deck.pdf', 'attachments/deck.pdf',
             'application/pdf', 128, ?, 'local_file', '', 0, 'note_upload', 's1'),
            ('att-cataloged-queued', 'workspace-1', 'session-1', 'q.pdf', 'attachments/q.pdf',
             'application/pdf', 128, ?, 'private_cloud', 'old/key', 0, 'note_upload', 's1q'),
            ('att-cataloged-attempted', 'workspace-1', 'session-1', 'a.pdf', 'attachments/a.pdf',
             'application/pdf', 128, ?, 'private_cloud', 'old/scheduled-key', 0, 'note_upload', 's1a')",
    )
    .bind(&sha256)
    .bind(&sha256)
    .bind(&sha256)
    .execute(db.pool())
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO attachment_local_state (
            attachment_id, session_id, relative_path, availability
         ) VALUES
            ('att-local', 'session-1', 'attachments/deck.pdf', 'present'),
            ('att-cataloged-queued', 'session-1', 'attachments/q.pdf', 'present'),
            ('att-cataloged-attempted', 'session-1', 'attachments/a.pdf', 'present')",
    )
    .execute(db.pool())
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO attachment_transfer_jobs (
            id, attachment_id, session_id, workspace_id, direction,
            expected_sha256, expected_size_bytes, object_key, phase, attempt_count
         ) VALUES
            ('job-del', 'att-cataloged-queued', 'session-1', 'workspace-1', 'delete', ?, 128, 'old/key', 'queued', 0),
            ('job-del-attempted', 'att-cataloged-attempted', 'session-1', 'workspace-1', 'delete', ?, 128, 'old/scheduled-key', 'retry_wait', 1)",
    )
    .bind(&sha256)
    .bind(&sha256)
    .execute(db.pool())
    .await
    .unwrap();

    assert!(
        set_attachment_cloud_sync_enabled(db.pool(), "session-1", "att-cataloged-queued", true)
            .await
            .unwrap()
    );
    assert!(
        set_attachment_cloud_sync_enabled(db.pool(), "session-1", "att-cataloged-attempted", true)
            .await
            .unwrap()
    );

    let updated = set_attachment_cloud_sync_enabled(db.pool(), "session-1", "att-local", true)
        .await
        .unwrap();
    assert!(updated);

    let enabled: i64 = sqlx::query_scalar(
        "SELECT cloud_sync_enabled FROM session_attachments WHERE id = 'att-local'",
    )
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(enabled, 1);

    let delete_phase: String =
        sqlx::query_scalar("SELECT phase FROM attachment_transfer_jobs WHERE id = 'job-del'")
            .fetch_one(db.pool())
            .await
            .unwrap();
    assert_eq!(delete_phase, "completed");

    // An already-attempted retry_wait delete job may have scheduled a server deletion, so
    // re-enabling sync must leave it retryable for the runner to cancel explicitly.
    let attempted_delete_phase: String = sqlx::query_scalar(
        "SELECT phase FROM attachment_transfer_jobs WHERE id = 'job-del-attempted'",
    )
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(attempted_delete_phase, "retry_wait");

    let upload_jobs: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM attachment_transfer_jobs
         WHERE attachment_id = 'att-local' AND direction = 'upload' AND phase = 'queued'",
    )
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(upload_jobs, 1);

    // Simulate uploaded attachment, then disable cloud sync.
    sqlx::query(
        "UPDATE session_attachments
         SET cloud_object_key = 'private/obj-1', storage_kind = 'cloud_backed'
         WHERE id = 'att-local'",
    )
    .execute(db.pool())
    .await
    .unwrap();

    let disabled = set_attachment_cloud_sync_enabled(db.pool(), "session-1", "att-local", false)
        .await
        .unwrap();
    assert!(disabled);

    let enabled_after: i64 = sqlx::query_scalar(
        "SELECT cloud_sync_enabled FROM session_attachments WHERE id = 'att-local'",
    )
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(enabled_after, 0);

    let queued_uploads: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM attachment_transfer_jobs
         WHERE attachment_id = 'att-local' AND direction = 'upload' AND phase = 'queued'",
    )
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(queued_uploads, 0);

    let queued_deletes: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM attachment_transfer_jobs
         WHERE attachment_id = 'att-local' AND direction = 'delete' AND phase = 'queued'",
    )
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(queued_deletes, 1);

    // Cloud-only absent attachment schedules preservation download when disabling sync.
    sqlx::query(
        "INSERT INTO session_attachments (
            id, workspace_id, session_id, filename, relative_path,
            content_type, size_bytes, sha256, storage_kind,
            cloud_object_key, cloud_sync_enabled, source_type, source_id
         ) VALUES (
            'att-cloud-only', 'workspace-1', 'session-1', 'notes.pdf', 'attachments/notes.pdf',
            'application/pdf', 256, ?, 'cloud_backed', 'private/obj-2', 1, 'note_upload', 's2'
         )",
    )
    .bind(&sha256)
    .execute(db.pool())
    .await
    .unwrap();

    assert!(
        set_attachment_cloud_sync_enabled(db.pool(), "session-1", "att-cloud-only", false)
            .await
            .unwrap()
    );
    let queued_downloads: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM attachment_transfer_jobs
         WHERE attachment_id = 'att-cloud-only' AND direction = 'download' AND phase = 'queued'",
    )
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(queued_downloads, 1);

    let queued_cloud_deletes: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM attachment_transfer_jobs
         WHERE attachment_id = 'att-cloud-only' AND direction = 'delete' AND phase = 'queued'",
    )
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(queued_cloud_deletes, 0);

    // Missing attachment returns false.
    assert!(
        !set_attachment_cloud_sync_enabled(db.pool(), "session-1", "att-missing", true)
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn attachment_local_state_absent_version_migration_is_plain_and_downgrade_safe() {
    let id = "20261129120000_attachment_local_state_absent_version";
    let migration = APP_MIGRATION_STEPS
        .iter()
        .find(|step| step.id == id)
        .unwrap();
    assert_eq!(migration.scope, anlg_db_migrate::MigrationScope::Plain);

    let db = Db::connect_memory_plain().await.unwrap();
    anlg_db_migrate::migrate(
        &db,
        anlg_db_migrate::DbSchema {
            steps: migration_steps_before(id),
            validate_cloudsync_table: cloudsync_alter_guard_required,
        },
    )
    .await
    .unwrap();

    let sha_evicted = "a".repeat(64);
    let sha_preserving = "b".repeat(64);
    let sha_note = "c".repeat(64);
    sqlx::query(
        "INSERT INTO session_attachments (
           id, workspace_id, session_id, filename, relative_path, content_type,
           size_bytes, sha256, storage_kind, cloud_object_key, cloud_sync_enabled,
           source_type, source_id
         ) VALUES
           ('session-audio:evicted', 'ws1', 'evicted', 'audio.mp3', 'audio.mp3', 'audio/mpeg',
            128, ?, 'private_cloud', 'ws1/evicted.anb1', 1, 'session_audio', 'primary'),
           ('session-audio:preserving', 'ws1', 'preserving', 'audio.mp3', 'audio.mp3', 'audio/mpeg',
            128, ?, 'private_cloud', 'ws1/preserving.anb1', 0, 'session_audio', 'primary'),
           ('att-note', 'ws1', 'note', 'deck.pdf', 'attachments/deck.pdf', 'application/pdf',
            128, ?, 'private_cloud', 'ws1/deck.anb1', 1, 'note_upload', 'deck.pdf')",
    )
    .bind(&sha_evicted)
    .bind(&sha_preserving)
    .bind(&sha_note)
    .execute(db.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO attachment_transfer_jobs (
           id, attachment_id, session_id, workspace_id, direction,
           expected_sha256, expected_size_bytes, object_key, phase
         ) VALUES (
           'job-preserve', 'session-audio:preserving', 'preserving', 'ws1', 'download',
           ?, 128, 'ws1/preserving.anb1', 'queued'
         )",
    )
    .bind(&sha_preserving)
    .execute(db.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO attachment_local_state (attachment_id, session_id, relative_path, availability)
         VALUES
           ('session-audio:s1', 's1', 'audio.mp3', 'absent'),
           ('session-audio:evicted', 'evicted', 'audio.mp3', 'absent'),
           ('session-audio:preserving', 'preserving', 'audio.mp3', 'absent'),
           ('att-note', 'note', 'attachments/deck.pdf', 'absent')",
    )
    .execute(db.pool())
    .await
    .unwrap();

    prepare_schema(&db).await.unwrap();

    // Uncataloged rows, ordinary note uploads, and preservation downloads stay blank, while
    // legacy retention-evicted primary session audio backfills its catalog sha256.
    let states: Vec<(String, String, i64)> = sqlx::query_as(
        "SELECT attachment_id, absent_sha256, pending_unlink
         FROM attachment_local_state
         ORDER BY attachment_id",
    )
    .fetch_all(db.pool())
    .await
    .unwrap();
    assert_eq!(
        states,
        vec![
            ("att-note".to_string(), "".to_string(), 0),
            ("session-audio:evicted".to_string(), sha_evicted, 0),
            ("session-audio:preserving".to_string(), "".to_string(), 0),
            ("session-audio:s1".to_string(), "".to_string(), 0),
        ]
    );

    // Older builds inserting without specifying `absent_sha256` or `pending_unlink` continue to
    // succeed via column defaults.
    sqlx::query(
        "INSERT INTO attachment_local_state (attachment_id, session_id, relative_path, availability)
         VALUES ('session-audio:s2', 's2', 'audio.mp3', 'present')",
    )
    .execute(db.pool())
    .await
    .unwrap();
}

#[tokio::test]
async fn opt_out_of_retention_evicted_audio_skips_download_and_fences_inflight_uploads() {
    let db = test_db().await;
    let pool = db.pool();
    let sha = "a".repeat(64);
    sqlx::query(
        "INSERT INTO sessions (id, workspace_id, title) VALUES
           ('s-evicted', 'ws1', 'Evicted'),
           ('s-uploading', 'ws1', 'Uploading')",
    )
    .execute(pool)
    .await
    .unwrap();

    // 1. Retention-evicted session_audio with cloud backup: opting out must NOT queue a
    // preservation download or remote delete, and must fence any active explicit-restore download.
    sqlx::query(
        "INSERT INTO session_attachments (
           id, workspace_id, session_id, filename, relative_path, content_type,
           size_bytes, sha256, storage_kind, cloud_object_key, cloud_sync_enabled,
           source_type, source_id
         ) VALUES (
           'session-audio:s-evicted', 'ws1', 's-evicted', 'audio.mp3', 'audio.mp3', 'audio/mpeg',
           512, ?, 'private_cloud', 'ws1/evicted.anb1', 1, 'session_audio', 'primary'
         )",
    )
    .bind(&sha)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO attachment_local_state (
           attachment_id, session_id, relative_path, availability, absent_sha256
         ) VALUES ('session-audio:s-evicted', 's-evicted', 'audio.mp3', 'absent', ?)",
    )
    .bind(&sha)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO attachment_transfer_jobs (
           id, attachment_id, session_id, workspace_id, direction,
           expected_sha256, expected_size_bytes, object_key, cache_id, phase, attempt_count
         ) VALUES (
           'job-dl-evicted', 'session-audio:s-evicted', 's-evicted', 'ws1', 'download',
           ?, 512, 'ws1/evicted.anb1', 'dl-cache', 'transferring', 1
         )",
    )
    .bind(&sha)
    .execute(pool)
    .await
    .unwrap();

    assert!(
        set_attachment_cloud_sync_enabled(pool, "s-evicted", "session-audio:s-evicted", false)
            .await
            .unwrap()
    );
    let evicted_pending: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM attachment_transfer_jobs
         WHERE attachment_id = 'session-audio:s-evicted' AND phase <> 'completed'",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(evicted_pending, 0);
    let (dl_phase, dl_attempt): (String, i64) = sqlx::query_as(
        "SELECT phase, attempt_count FROM attachment_transfer_jobs WHERE id = 'job-dl-evicted'",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(dl_phase, "completed");
    assert_eq!(dl_attempt, 2);

    // Re-enabling cloud sync on retention-evicted audio also must NOT enqueue auto-download.
    assert!(
        set_attachment_cloud_sync_enabled(pool, "s-evicted", "session-audio:s-evicted", true)
            .await
            .unwrap()
    );
    let evicted_after_reenable: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM attachment_transfer_jobs
         WHERE attachment_id = 'session-audio:s-evicted' AND phase <> 'completed'",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(evicted_after_reenable, 0);

    // 2. Opting out while an upload has only an unpromoted reservation key fences the upload
    // without enqueuing an orphan delete (another device may have promoted that shared key),
    // while an upload with durable promotion ownership DOES enqueue an orphan delete and clears
    // its promotion marker.
    sqlx::query(
        "INSERT INTO sessions (id, workspace_id, title)
         VALUES ('s-uploading-promoted', 'ws1', 'UploadingPromoted')",
    )
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO session_attachments (
           id, workspace_id, session_id, filename, relative_path, content_type,
           size_bytes, sha256, storage_kind, cloud_object_key, cloud_sync_enabled,
           source_type, source_id
         ) VALUES
           ('att-uploading', 'ws1', 's-uploading', 'deck.pdf', 'attachments/deck.pdf',
            'application/pdf', 256, ?, 'local_file', '', 1, 'note_upload', 'deck.pdf'),
           ('att-uploading-promoted', 'ws1', 's-uploading-promoted', 'deck2.pdf',
            'attachments/deck2.pdf', 'application/pdf', 256, ?, 'local_file', '', 1,
            'note_upload', 'deck2.pdf')",
    )
    .bind(&sha)
    .bind(&sha)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO attachment_local_state (attachment_id, session_id, relative_path, availability)
         VALUES
           ('att-uploading', 's-uploading', 'attachments/deck.pdf', 'present'),
           ('att-uploading-promoted', 's-uploading-promoted', 'attachments/deck2.pdf', 'present')",
    )
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO attachment_transfer_jobs (
           id, attachment_id, session_id, workspace_id, direction,
           expected_sha256, expected_size_bytes, object_key, cache_id, phase, attempt_count
         ) VALUES
           ('job-up-active', 'att-uploading', 's-uploading', 'ws1', 'upload',
            ?, 256, 'ws1/reserved-obj.anb1', 'up-cache', 'transferring', 1),
           ('job-up-promoted', 'att-uploading-promoted', 's-uploading-promoted', 'ws1', 'upload',
            ?, 256, 'ws1/promoted-obj.anb1', 'up-cache-2', 'finalizing', 1)",
    )
    .bind(&sha)
    .bind(&sha)
    .execute(pool)
    .await
    .unwrap();
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
    set_upload_job_promoted_by_attempt(
        &mut tx,
        "job-up-promoted",
        "s-uploading-promoted",
        "ws1/promoted-obj.anb1",
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();

    assert!(
        set_attachment_cloud_sync_enabled(pool, "s-uploading", "att-uploading", false)
            .await
            .unwrap()
    );
    assert!(
        set_attachment_cloud_sync_enabled(
            pool,
            "s-uploading-promoted",
            "att-uploading-promoted",
            false,
        )
        .await
        .unwrap()
    );
    let (up_phase, up_attempt, up_cache): (String, i64, String) = sqlx::query_as(
        "SELECT phase, attempt_count, cache_id FROM attachment_transfer_jobs WHERE id = 'job-up-active'",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(up_phase, "completed");
    assert_eq!(up_attempt, 2);
    assert_eq!(up_cache, "");

    let unpromoted_deletes: Vec<(String, String)> = sqlx::query_as(
        "SELECT object_key, phase FROM attachment_transfer_jobs
         WHERE attachment_id = 'att-uploading' AND direction = 'delete'",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    assert!(
        unpromoted_deletes.is_empty(),
        "unpromoted reservation key must not enqueue orphan delete on opt-out, got {unpromoted_deletes:?}"
    );

    let (promoted_phase, promoted_attempt, promoted_cache): (String, i64, String) = sqlx::query_as(
        "SELECT phase, attempt_count, cache_id FROM attachment_transfer_jobs WHERE id = 'job-up-promoted'",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(promoted_phase, "completed");
    assert_eq!(promoted_attempt, 2);
    assert_eq!(promoted_cache, "");
    assert_eq!(
        get_upload_job_promoted_object_key(pool, "job-up-promoted")
            .await
            .unwrap(),
        None
    );

    let promoted_deletes: Vec<(String, String)> = sqlx::query_as(
        "SELECT object_key, phase FROM attachment_transfer_jobs
         WHERE attachment_id = 'att-uploading-promoted' AND direction = 'delete'",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(
        promoted_deletes,
        vec![("ws1/promoted-obj.anb1".to_string(), "queued".to_string())]
    );
}

#[tokio::test]
async fn orphan_delete_jobs_for_reserved_keys_survive_opt_out_retries_and_reenable() {
    let db = test_db().await;
    let pool = db.pool();
    let sha = "d".repeat(64);
    sqlx::query("INSERT INTO sessions (id, workspace_id, title) VALUES ('s1', 'ws1', 'Orphans')")
        .execute(pool)
        .await
        .unwrap();

    // Uncataloged attachment (cloud_object_key == '') with orphan delete jobs for reserved keys,
    // plus a cataloged attachment (cloud_object_key == job.object_key) to verify normal completion.
    sqlx::query(
        "INSERT INTO session_attachments (
           id, workspace_id, session_id, filename, relative_path, content_type,
           size_bytes, sha256, storage_kind, cloud_object_key, cloud_sync_enabled,
           source_type, source_id
         ) VALUES
           ('att-orphan', 'ws1', 's1', 'orphan.pdf', 'attachments/orphan.pdf', 'application/pdf',
            256, ?, 'local_file', '', 0, 'note_upload', 'orphan.pdf'),
           ('att-cataloged', 'ws1', 's1', 'cat.pdf', 'attachments/cat.pdf', 'application/pdf',
            256, ?, 'private_cloud', 'ws1/cataloged.anb1', 0, 'note_upload', 'cat.pdf')",
    )
    .bind(&sha)
    .bind(&sha)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO attachment_local_state (attachment_id, session_id, relative_path, availability)
         VALUES
           ('att-orphan', 's1', 'attachments/orphan.pdf', 'present'),
           ('att-cataloged', 's1', 'attachments/cat.pdf', 'present')",
    )
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO attachment_transfer_jobs (
           id, attachment_id, session_id, workspace_id, direction,
           expected_sha256, expected_size_bytes, object_key, phase, attempt_count
         ) VALUES
           ('job-orphan-queued', 'att-orphan', 's1', 'ws1', 'delete', ?, 256, 'ws1/orphan-queued.anb1', 'queued', 0),
           ('job-orphan-failed', 'att-orphan', 's1', 'ws1', 'delete', ?, 256, 'ws1/orphan-failed.anb1', 'failed', 1),
           ('job-cataloged-failed', 'att-cataloged', 's1', 'ws1', 'delete', ?, 256, 'ws1/cataloged.anb1', 'failed', 1)",
    )
    .bind(&sha)
    .bind(&sha)
    .bind(&sha)
    .execute(pool)
    .await
    .unwrap();

    // 1. Retrying opt-out keeps queued orphan deletes and recreates failed orphan deletes as queued
    //    (with a fresh job id), while recreating failed cataloged deletes from cloud_object_key.
    assert!(
        set_attachment_cloud_sync_enabled(pool, "s1", "att-orphan", false)
            .await
            .unwrap()
    );
    assert!(
        set_attachment_cloud_sync_enabled(pool, "s1", "att-cataloged", false)
            .await
            .unwrap()
    );

    let orphan_active_after_optout: Vec<(String, String)> = sqlx::query_as(
        "SELECT object_key, phase FROM attachment_transfer_jobs
         WHERE attachment_id = 'att-orphan' AND direction = 'delete' AND phase <> 'completed'
         ORDER BY object_key",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(
        orphan_active_after_optout,
        vec![
            ("ws1/orphan-failed.anb1".to_string(), "queued".to_string()),
            ("ws1/orphan-queued.anb1".to_string(), "queued".to_string()),
        ]
    );
    let old_failed_phase: String = sqlx::query_scalar(
        "SELECT phase FROM attachment_transfer_jobs WHERE id = 'job-orphan-failed'",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(old_failed_phase, "completed");

    let cataloged_after_optout: Vec<(String, String)> = sqlx::query_as(
        "SELECT object_key, phase FROM attachment_transfer_jobs
         WHERE attachment_id = 'att-cataloged' AND direction = 'delete' AND phase <> 'completed'",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(
        cataloged_after_optout,
        vec![("ws1/cataloged.anb1".to_string(), "queued".to_string())]
    );

    // 2. Re-enabling cloud sync preserves queued orphan deletes and recreates failed orphan deletes,
    //    while still completing normal unattempted cataloged delete jobs.
    sqlx::query(
        "UPDATE attachment_transfer_jobs
         SET phase = 'failed'
         WHERE attachment_id = 'att-orphan'
           AND object_key = 'ws1/orphan-failed.anb1'
           AND phase = 'queued'",
    )
    .execute(pool)
    .await
    .unwrap();

    assert!(
        set_attachment_cloud_sync_enabled(pool, "s1", "att-orphan", true)
            .await
            .unwrap()
    );
    assert!(
        set_attachment_cloud_sync_enabled(pool, "s1", "att-cataloged", true)
            .await
            .unwrap()
    );

    let orphan_active_after_reenable: Vec<(String, String)> = sqlx::query_as(
        "SELECT object_key, phase FROM attachment_transfer_jobs
         WHERE attachment_id = 'att-orphan' AND direction = 'delete' AND phase <> 'completed'
         ORDER BY object_key",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(
        orphan_active_after_reenable,
        vec![
            ("ws1/orphan-failed.anb1".to_string(), "queued".to_string()),
            ("ws1/orphan-queued.anb1".to_string(), "queued".to_string()),
        ]
    );

    let cataloged_active_after_reenable: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM attachment_transfer_jobs
         WHERE attachment_id = 'att-cataloged' AND direction = 'delete' AND phase <> 'completed'",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(cataloged_active_after_reenable, 0);
}
