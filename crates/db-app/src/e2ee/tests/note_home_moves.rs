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
        "SELECT workspace_id, title FROM sessions
         UNION ALL SELECT workspace_id, body FROM session_documents",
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
