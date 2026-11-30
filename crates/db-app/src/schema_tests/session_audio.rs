use super::*;

async fn insert_sessions(db: &Db) {
    sqlx::raw_sql(
        r#"INSERT INTO sessions (id, created_at) VALUES
             ('idle', '2026-01-01T00:00:00.000Z'),
             ('processing', '2026-01-01T00:00:00.000Z'),
             ('capturing', '2026-01-01T00:00:00.000Z'),
             ('no-words', 'not a date');

           INSERT INTO transcripts (id, session_id, words_json) VALUES
             ('t-idle', 'idle', '[{"text":"hi"}]'),
             ('t-processing', 'processing', '[{"text":"hi"}]'),
             ('t-no-words', 'no-words', '[]');

           INSERT INTO session_attachments (
             id, session_id, source_type, source_id, metadata_json, deleted_at
           ) VALUES
             ('session-audio:processing', 'processing', 'session_audio', 'primary',
              '{"transcript_status":"processing"}', NULL),
             ('session-audio:idle', 'idle', 'session_audio', 'primary', '{}',
              '2026-01-02T00:00:00.000Z');

           INSERT INTO app_settings (id, value_json)
           VALUES ('capture_lifecycle_pending:capturing', '{}');"#,
    )
    .execute(db.pool())
    .await
    .unwrap();
}

#[tokio::test]
async fn session_audio_retention_skips_sessions_still_owned_by_capture_or_transcription() {
    let db = test_db().await;
    let pool = db.pool();
    insert_sessions(&db).await;

    assert_eq!(
        list_session_audio_retention_candidates(pool).await.unwrap(),
        vec![
            SessionAudioRetentionCandidate {
                session_id: "idle".into(),
                created_at_ms: Some(1_767_225_600_000),
                has_words: true,
            },
            SessionAudioRetentionCandidate {
                session_id: "no-words".into(),
                created_at_ms: None,
                has_words: false,
            },
        ]
    );
    assert!(
        get_session_audio_retention_candidate(pool, "idle")
            .await
            .unwrap()
            .is_some()
    );
    for claimed in ["processing", "capturing"] {
        assert_eq!(
            get_session_audio_retention_candidate(pool, claimed)
                .await
                .unwrap(),
            None
        );
    }
    assert!(session_audio_is_processed(pool, "idle").await.unwrap());
    assert!(
        !session_audio_is_processed(pool, "processing")
            .await
            .unwrap()
    );
    assert!(!session_audio_is_processed(pool, "no-words").await.unwrap());
}

#[tokio::test]
async fn logically_deleted_session_audio_is_listed_until_marked_absent() {
    let db = test_db().await;
    let pool = db.pool();
    insert_sessions(&db).await;

    assert_eq!(
        list_logically_deleted_session_audio(pool).await.unwrap(),
        vec!["idle".to_string()]
    );
    assert!(
        session_audio_is_logically_deleted(pool, "idle")
            .await
            .unwrap()
    );
    assert!(
        !session_audio_is_logically_deleted(pool, "processing")
            .await
            .unwrap()
    );

    mark_session_audio_absent(pool, "idle", "").await.unwrap();

    assert!(
        list_logically_deleted_session_audio(pool)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        !session_audio_is_logically_deleted(pool, "idle")
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn mark_session_audio_absent_skips_unrecorded_notes_records_version_and_invalidates_transferring_downloads()
 {
    let db = test_db().await;
    let pool = db.pool();
    let sha = "a".repeat(64);
    sqlx::query(
        "INSERT INTO sessions (id, workspace_id) VALUES ('text-only', 'ws1'), ('recorded', 'ws1')",
    )
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO session_attachments (
           id, workspace_id, session_id, filename, relative_path, content_type,
           size_bytes, sha256, storage_kind, cloud_object_key, cloud_sync_enabled,
           source_type, source_id
         ) VALUES (
           'session-audio:recorded', 'ws1', 'recorded', 'audio.mp3', 'audio.mp3', 'audio/mpeg',
           128, ?, 'private_cloud', 'ws1/audio.anb1', 1, 'session_audio', 'primary'
         )",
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
           'job-dl', 'session-audio:recorded', 'recorded', 'ws1', 'download',
           ?, 128, 'ws1/audio.anb1', 'cache-1', 'transferring', 2
         )",
    )
    .bind(&sha)
    .execute(pool)
    .await
    .unwrap();

    // Notes with no cataloged recording must not receive an `absent` marker.
    mark_session_audio_absent(pool, "text-only", &sha)
        .await
        .unwrap();
    let text_only_rows: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM attachment_local_state WHERE session_id = 'text-only'",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(text_only_rows, 0);

    // Recorded note records the evicted sha256 and invalidates the in-flight transferring download.
    mark_session_audio_absent(pool, "recorded", &sha)
        .await
        .unwrap();
    let (availability, absent_sha, pending_unlink): (String, String, i64) = sqlx::query_as(
        "SELECT availability, absent_sha256, pending_unlink FROM attachment_local_state
         WHERE attachment_id = 'session-audio:recorded'",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(availability, "absent");
    assert_eq!(absent_sha, sha);
    assert_eq!(pending_unlink, 0);

    let (phase, attempt_count, cache_id): (String, i64, String) = sqlx::query_as(
        "SELECT phase, attempt_count, cache_id FROM attachment_transfer_jobs WHERE id = 'job-dl'",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(phase, "completed");
    assert_eq!(attempt_count, 3);
    assert_eq!(cache_id, "");
}

#[tokio::test]
async fn begin_session_audio_unlink_keeps_failed_unlink_retryable_and_scopes_to_evicted_version() {
    let db = test_db().await;
    let pool = db.pool();
    let sha_a = "a".repeat(64);
    let sha_b = "b".repeat(64);
    sqlx::query("INSERT INTO sessions (id, workspace_id) VALUES ('s1', 'ws1')")
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO session_attachments (
           id, workspace_id, session_id, filename, relative_path, content_type,
           size_bytes, sha256, storage_kind, cloud_object_key, cloud_sync_enabled,
           source_type, source_id, deleted_at
         ) VALUES (
           'session-audio:s1', 'ws1', 's1', 'audio.mp3', 'audio.mp3', 'audio/mpeg',
           128, ?, 'private_cloud', 'ws1/a.anb1', 1, 'session_audio', 'primary',
           '2026-07-18T00:00:00.000Z'
         )",
    )
    .bind(&sha_a)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO attachment_transfer_jobs (
           id, attachment_id, session_id, workspace_id, direction,
           expected_sha256, expected_size_bytes, object_key, cache_id, phase, attempt_count
         ) VALUES (
           'job-dl-a', 'session-audio:s1', 's1', 'ws1', 'download',
           ?, 128, 'ws1/a.anb1', 'cache-a', 'transferring', 1
         )",
    )
    .bind(&sha_a)
    .execute(pool)
    .await
    .unwrap();

    // Pre-unlink fence marks absent + pending_unlink = 1 and invalidates in-flight download A,
    // while keeping the session selectable for retry until unlink succeeds.
    assert!(
        begin_session_audio_unlink(pool, "s1", &sha_a)
            .await
            .unwrap()
    );
    assert_eq!(
        list_logically_deleted_session_audio(pool).await.unwrap(),
        vec!["s1".to_string()]
    );
    assert!(
        session_audio_is_logically_deleted(pool, "s1")
            .await
            .unwrap()
    );
    let (phase_a, attempt_a): (String, i64) = sqlx::query_as(
        "SELECT phase, attempt_count FROM attachment_transfer_jobs WHERE id = 'job-dl-a'",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(phase_a, "completed");
    assert_eq!(attempt_a, 2);

    // Completing unlink clears pending_unlink and removes it from future tombstone sweeps.
    assert!(
        finish_session_audio_unlink(pool, "s1", &sha_a)
            .await
            .unwrap()
    );
    assert!(
        list_logically_deleted_session_audio(pool)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        !session_audio_is_logically_deleted(pool, "s1")
            .await
            .unwrap()
    );

    // Newer version B syncs under the same attachment id with a queued download.
    sqlx::query(
        "UPDATE session_attachments
         SET sha256 = ?, cloud_object_key = 'ws1/b.anb1', deleted_at = NULL
         WHERE id = 'session-audio:s1'",
    )
    .bind(&sha_b)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO attachment_transfer_jobs (
           id, attachment_id, session_id, workspace_id, direction,
           expected_sha256, expected_size_bytes, object_key, phase
         ) VALUES (
           'job-dl-b', 'session-audio:s1', 's1', 'ws1', 'download',
           ?, 128, 'ws1/b.anb1', 'queued'
         )",
    )
    .bind(&sha_b)
    .execute(pool)
    .await
    .unwrap();

    // Evicting version A (or an empty sweep with empty expected_sha256) must NEVER overwrite
    // version A's absence marker with version B's hash or cancel version B's download.
    mark_session_audio_absent(pool, "s1", &sha_a).await.unwrap();
    mark_session_audio_absent(pool, "s1", "").await.unwrap();
    let (absent_sha, pending_unlink): (String, i64) = sqlx::query_as(
        "SELECT absent_sha256, pending_unlink FROM attachment_local_state
         WHERE attachment_id = 'session-audio:s1'",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(absent_sha, sha_a);
    assert_eq!(pending_unlink, 0);

    let phase_b: String =
        sqlx::query_scalar("SELECT phase FROM attachment_transfer_jobs WHERE id = 'job-dl-b'")
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(phase_b, "queued");
}

#[tokio::test]
async fn session_audio_absence_fences_inflight_uploads_and_queues_orphan_delete_for_evicted_version()
 {
    let db = test_db().await;
    let pool = db.pool();
    let sha_a = "a".repeat(64);
    let sha_b = "b".repeat(64);
    sqlx::query("INSERT INTO sessions (id, workspace_id) VALUES ('s1', 'ws1')")
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO session_attachments (
           id, workspace_id, session_id, filename, relative_path, content_type,
           size_bytes, sha256, storage_kind, cloud_object_key, cloud_sync_enabled,
           source_type, source_id
         ) VALUES (
           'session-audio:s1', 'ws1', 's1', 'audio.mp3', 'audio.mp3', 'audio/mpeg',
           256, ?, 'local_file', '', 1, 'session_audio', 'primary'
         )",
    )
    .bind(&sha_a)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO attachment_local_state (attachment_id, session_id, relative_path, availability)
         VALUES ('session-audio:s1', 's1', 'audio.mp3', 'present')",
    )
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO attachment_transfer_jobs (
           id, attachment_id, session_id, workspace_id, direction,
           expected_sha256, expected_size_bytes, object_key, cache_id, phase, attempt_count
         ) VALUES
           ('job-up-a', 'session-audio:s1', 's1', 'ws1', 'upload',
            ?, 256, 'ws1/audio-a.anb1', 'up-cache-a', 'transferring', 1),
           ('job-up-b', 'session-audio:s1', 's1', 'ws1', 'upload',
            ?, 512, '', '', 'queued', 0)",
    )
    .bind(&sha_a)
    .bind(&sha_b)
    .execute(pool)
    .await
    .unwrap();

    assert!(
        begin_session_audio_unlink(pool, "s1", &sha_a)
            .await
            .unwrap()
    );

    let (phase_a, attempt_a, cache_a): (String, i64, String) = sqlx::query_as(
        "SELECT phase, attempt_count, cache_id FROM attachment_transfer_jobs WHERE id = 'job-up-a'",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(phase_a, "completed");
    assert_eq!(attempt_a, 2);
    assert_eq!(cache_a, "");

    let orphan_deletes: Vec<(String, String)> = sqlx::query_as(
        "SELECT object_key, phase FROM attachment_transfer_jobs
         WHERE attachment_id = 'session-audio:s1' AND direction = 'delete'",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(
        orphan_deletes,
        vec![("ws1/audio-a.anb1".to_string(), "queued".to_string())]
    );

    // Newer version B's upload job must remain untouched.
    let phase_b: String =
        sqlx::query_scalar("SELECT phase FROM attachment_transfer_jobs WHERE id = 'job-up-b'")
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(phase_b, "queued");
}
