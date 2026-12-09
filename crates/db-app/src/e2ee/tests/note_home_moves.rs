use super::*;

async fn device_of(account: &str) -> anlg_db_core::Db {
    let db = test_db().await;
    crate::claim_cloudsync_workspace(db.pool(), account)
        .await
        .unwrap();
    db
}

#[tokio::test]
async fn a_moved_note_leaves_other_devices_and_their_later_edits_become_conflicts() {
    let workspace_keys = keys("account-a");
    let a = device_of("account-a").await;
    let b = device_of("account-a").await;
    let c = device_of("account-a").await;
    sqlx::query(
        "INSERT INTO sessions (id, workspace_id, owner_user_id, title)
         VALUES ('note', 'account-a', 'account-a', 'Plan');
         INSERT INTO session_documents (id, workspace_id, session_id, body)
         VALUES ('doc', 'account-a', 'note', 'Agenda')",
    )
    .execute(a.pool())
    .await
    .unwrap();
    encrypt_e2ee_replica_changes(a.pool(), &workspace_keys)
        .await
        .unwrap();
    for other in [&b, &c] {
        copy_replica(a.pool(), other.pool()).await;
        apply_e2ee_replica_changes(other.pool(), &workspace_keys)
            .await
            .unwrap();
    }

    let on_device = crate::ensure_device_home(a.pool()).await.unwrap();
    crate::move_session_home(a.pool(), "note", &on_device)
        .await
        .unwrap();
    encrypt_e2ee_replica_changes(a.pool(), &workspace_keys)
        .await
        .unwrap();
    copy_replica(a.pool(), c.pool()).await;
    apply_e2ee_replica_changes(c.pool(), &workspace_keys)
        .await
        .unwrap();
    let left_on_c: i64 = sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM sessions) + (SELECT count(*) FROM session_documents)",
    )
    .fetch_one(c.pool())
    .await
    .unwrap();
    assert_eq!(left_on_c, 0);
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    sqlx::query("UPDATE session_documents SET body = 'Agenda from B' WHERE id = 'doc'")
        .execute(b.pool())
        .await
        .unwrap();
    encrypt_e2ee_replica_changes(b.pool(), &workspace_keys)
        .await
        .unwrap();

    copy_replica(b.pool(), a.pool()).await;
    let stats = apply_e2ee_replica_changes(a.pool(), &workspace_keys)
        .await
        .unwrap();

    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT workspace_id, value FROM (
           SELECT 0 AS part, workspace_id, title AS value FROM sessions
           UNION ALL SELECT 1, workspace_id, body FROM session_documents
         ) ORDER BY part",
    )
    .fetch_all(a.pool())
    .await
    .unwrap();
    assert_eq!(
        rows,
        [(on_device.clone(), "Plan"), (on_device.clone(), "Agenda")]
            .map(|(home, value)| (home, value.to_string()))
    );
    assert_eq!(stats.recorded_conflicts, 1);
    let conflicts = list_e2ee_field_conflicts(a.pool(), "session_documents", "doc", false)
        .await
        .unwrap();
    assert_eq!(conflicts.len(), 1);
    assert_eq!(
        (
            conflicts[0].workspace_id.as_str(),
            conflicts[0].field_name.as_str(),
            conflicts[0].lost_side.as_str(),
            conflicts[0].value_json.as_str(),
        ),
        (on_device.as_str(), "body", "remote", "\"Agenda from B\"")
    );
}

/// Table, row, field, revision, edit time and value of a record another device sealed.
type SealedEdit<'a> = (&'a str, &'a str, &'a str, u64, Option<u64>, Value);

async fn seal_into(
    db: &anlg_db_core::Db,
    workspace_keys: &HashMap<String, anlg_e2ee::WorkspaceKeyring>,
    edits: &[SealedEdit<'_>],
) {
    let key = workspace_keys["account-a"].active();
    for (table, row_id, field, revision, edited_at_ms, value) in edits {
        let sealed = key
            .seal_field_at(
                "account-a",
                table,
                row_id,
                field,
                "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                *revision,
                false,
                *edited_at_ms,
                value.clone(),
            )
            .unwrap();
        sqlx::query(
            "INSERT INTO e2ee_records (id, workspace_id, payload) VALUES (?, 'account-a', ?)
             ON CONFLICT(id) DO UPDATE SET payload = excluded.payload",
        )
        .bind(sealed.record_id)
        .bind(sealed.payload)
        .execute(db.pool())
        .await
        .unwrap();
    }
}

async fn kept_values(
    db: &anlg_db_core::Db,
    table: &str,
    row_id: &str,
) -> Vec<(String, String, String)> {
    list_e2ee_field_conflicts(db.pool(), table, row_id, false)
        .await
        .unwrap()
        .into_iter()
        .map(|conflict| {
            (
                conflict.workspace_id,
                conflict.field_name,
                conflict.value_json,
            )
        })
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect()
}

#[tokio::test]
async fn unseen_old_home_versions_of_a_moved_note_are_kept_whatever_their_clock() {
    let workspace_keys = keys("account-a");
    let a = device_of("account-a").await;
    sqlx::query(
        "INSERT INTO humans (id, workspace_id, name, email) VALUES
           ('ada', 'account-a', 'Ada', 'ada@acme.com'), ('bob', 'account-a', 'Bob', 'bob@acme.com');
         INSERT INTO sessions (id, workspace_id, owner_user_id, title)
           VALUES ('note', 'account-a', 'account-a', 'Plan');
         INSERT INTO session_participants (id, workspace_id, session_id, human_id)
           VALUES ('with-ada', 'account-a', 'note', 'ada');
         INSERT INTO transcripts (id, workspace_id, session_id, words_json)
           VALUES ('transcript', 'account-a', 'note', '[\"a0\"]')",
    )
    .execute(a.pool())
    .await
    .unwrap();
    encrypt_e2ee_replica_changes(a.pool(), &workspace_keys)
        .await
        .unwrap();
    let on_device = crate::ensure_device_home(a.pool()).await.unwrap();
    crate::move_session_home(a.pool(), "note", &on_device)
        .await
        .unwrap();
    let local_words = json!(
        (0..300)
            .map(|index| format!("a{index}"))
            .collect::<Vec<_>>()
    );
    sqlx::query("UPDATE transcripts SET words_json = ? WHERE id = 'transcript'")
        .bind(local_words.to_string())
        .execute(a.pool())
        .await
        .unwrap();

    // Writer clocks set before the move, or missing, don't hide an edit this
    // device never saw. A transcript is kept only once its chunks are complete.
    seal_into(
        &a,
        &workspace_keys,
        &[
            ("sessions", "note", "title", 100, None, json!("Plan from B")),
            (
                "session_participants",
                "with-ada",
                "human_id",
                100,
                Some(1),
                json!("bob"),
            ),
            (
                "transcripts",
                "transcript",
                "words_json#n",
                100,
                Some(1),
                json!(2),
            ),
            (
                "transcripts",
                "transcript",
                "words_json#0",
                100,
                Some(1),
                json!(["b0"]),
            ),
        ],
    )
    .await;
    let stats = apply_e2ee_replica_changes(a.pool(), &workspace_keys)
        .await
        .unwrap();
    assert_eq!(stats.recorded_conflicts, 2);
    assert!(stats.skipped_local_changes > 0);
    assert!(
        kept_values(&a, "transcripts", "transcript")
            .await
            .is_empty()
    );

    seal_into(
        &a,
        &workspace_keys,
        &[(
            "transcripts",
            "transcript",
            "words_json#1",
            100,
            Some(1),
            json!(["b1"]),
        )],
    )
    .await;
    apply_e2ee_replica_changes(a.pool(), &workspace_keys)
        .await
        .unwrap();
    // Only the tail chunk changes; the rest of B's transcript comes from the
    // old home's records, not from this device's own copy.
    seal_into(
        &a,
        &workspace_keys,
        &[(
            "transcripts",
            "transcript",
            "words_json#1",
            101,
            Some(1),
            json!(["b1", "b2"]),
        )],
    )
    .await;
    apply_e2ee_replica_changes(a.pool(), &workspace_keys)
        .await
        .unwrap();

    // A shorter transcript retires its tail chunk with a null.
    seal_into(
        &a,
        &workspace_keys,
        &[
            (
                "transcripts",
                "transcript",
                "words_json#n",
                101,
                Some(1),
                json!(1),
            ),
            (
                "transcripts",
                "transcript",
                "words_json#1",
                102,
                Some(1),
                Value::Null,
            ),
        ],
    )
    .await;
    apply_e2ee_replica_changes(a.pool(), &workspace_keys)
        .await
        .unwrap();

    let bob_on_device: String = sqlx::query_scalar(
        "SELECT id FROM humans WHERE workspace_id = ? AND email = 'bob@acme.com'",
    )
    .bind(&on_device)
    .fetch_one(a.pool())
    .await
    .unwrap();
    let kept =
        |field: &str, value: Value| (on_device.clone(), field.to_string(), value.to_string());
    assert_eq!(
        kept_values(&a, "sessions", "note").await,
        [kept("title", json!("Plan from B"))]
    );
    assert_eq!(
        kept_values(&a, "session_participants", "with-ada").await,
        [kept("human_id", json!(bob_on_device))]
    );
    assert_eq!(
        kept_values(&a, "transcripts", "transcript").await,
        [
            kept("words_json", json!(json!(["b0", "b1"]).to_string())),
            kept("words_json", json!(json!(["b0", "b1", "b2"]).to_string())),
            kept("words_json", json!(json!(["b0"]).to_string())),
        ]
        .into_iter()
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn a_row_another_device_adds_to_a_moved_note_follows_it() {
    let workspace_keys = keys("account-a");
    let a = device_of("account-a").await;
    let b = device_of("account-a").await;
    sqlx::query(
        "INSERT INTO humans (id, workspace_id, name, email)
           VALUES ('bob', 'account-a', 'Bob', 'bob@acme.com');
         INSERT INTO sessions (id, workspace_id, owner_user_id, title)
           VALUES ('note', 'account-a', 'account-a', 'Plan')",
    )
    .execute(a.pool())
    .await
    .unwrap();
    encrypt_e2ee_replica_changes(a.pool(), &workspace_keys)
        .await
        .unwrap();
    copy_replica(a.pool(), b.pool()).await;
    apply_e2ee_replica_changes(b.pool(), &workspace_keys)
        .await
        .unwrap();

    let on_device = crate::ensure_device_home(a.pool()).await.unwrap();
    crate::move_session_home(a.pool(), "note", &on_device)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO session_participants (id, workspace_id, session_id, human_id)
         VALUES ('with-bob', 'account-a', 'note', 'bob')",
    )
    .execute(b.pool())
    .await
    .unwrap();
    encrypt_e2ee_replica_changes(b.pool(), &workspace_keys)
        .await
        .unwrap();
    copy_replica(b.pool(), a.pool()).await;
    apply_e2ee_replica_changes(a.pool(), &workspace_keys)
        .await
        .unwrap();

    let (home, human): (String, String) = sqlx::query_as(
        "SELECT participant.workspace_id, human.workspace_id
         FROM session_participants AS participant
         JOIN humans AS human ON human.id = participant.human_id
         WHERE participant.id = 'with-bob'",
    )
    .fetch_one(a.pool())
    .await
    .unwrap();
    assert_eq!((home, human), (on_device.clone(), on_device.clone()));

    // A participant can arrive before its contact, and the contact before its organization.
    sqlx::query(
        "INSERT INTO session_participants (id, workspace_id, session_id, human_id)
         VALUES ('with-cy', 'account-a', 'note', 'cy')",
    )
    .execute(b.pool())
    .await
    .unwrap();
    for later in [
        None,
        Some(
            "INSERT INTO humans (id, workspace_id, name, email, organization_id)
             VALUES ('cy', 'account-a', 'Cy', 'cy@acme.com', 'globex')",
        ),
        Some(
            "INSERT INTO organizations (id, workspace_id, name) VALUES ('globex', 'account-a', 'Globex')",
        ),
    ] {
        if let Some(sql) = later {
            sqlx::query(sql).execute(b.pool()).await.unwrap();
        }
        encrypt_e2ee_replica_changes(b.pool(), &workspace_keys)
            .await
            .unwrap();
        copy_replica(b.pool(), a.pool()).await;
        apply_e2ee_replica_changes(a.pool(), &workspace_keys)
            .await
            .unwrap();
    }
    let homes: (String, String) = sqlx::query_as(
        "SELECT human.workspace_id, organization.workspace_id
         FROM session_participants AS participant
         JOIN humans AS human ON human.id = participant.human_id
         JOIN organizations AS organization ON organization.id = human.organization_id
         WHERE participant.id = 'with-cy'",
    )
    .fetch_one(a.pool())
    .await
    .unwrap();
    assert_eq!(homes, (on_device.clone(), on_device));
}
