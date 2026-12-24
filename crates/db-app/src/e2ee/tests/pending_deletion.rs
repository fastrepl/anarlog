use anlg_e2ee::WorkspaceKeyring;

use super::*;
use crate::PendingDeletionHold;
use crate::e2ee::replica_encrypt::persist_prepared_dirty_row_inner;

async fn seed(pool: &SqlitePool, id: &str) {
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO sessions (id, workspace_id, title) VALUES ('{id}', 'workspace-a', 'Standup'), ('{id}-other', 'workspace-a', 'Other');
         INSERT INTO session_documents (id, workspace_id, session_id, body_format, body) VALUES ('{id}', 'workspace-a', '{id}', 'markdown', 'My notes');
         INSERT INTO transcripts (id, workspace_id, session_id, words_json) VALUES ('{id}-capture', 'workspace-a', '{id}', '[{{\"text\":\"Hello\"}}]');
         INSERT INTO session_participants (id, workspace_id, session_id) VALUES ('{id}-guest', 'workspace-a', '{id}');"
    )))
    .execute(pool)
    .await
    .unwrap();
}

async fn tombstone(pool: &SqlitePool, id: &str, restore: bool) {
    tombstone_at(pool, id, "2099-01-01", restore).await;
}

async fn tombstone_at(pool: &SqlitePool, id: &str, at: &str, restore: bool) {
    let mut tx = pool.begin().await.unwrap();
    for table in [
        "session_documents",
        "transcripts",
        "session_participants",
        "session_tags",
    ] {
        crate::update_session_child_tombstone(&mut tx, table, id, at, restore)
            .await
            .unwrap();
    }
    crate::update_entity_mentions_tombstone(&mut tx, id, at, restore)
        .await
        .unwrap();
    crate::update_sessions_tombstone(&mut tx, id, at, restore)
        .await
        .unwrap();
    tx.commit().await.unwrap();
}

async fn dirty(pool: &SqlitePool) -> Vec<String> {
    sqlx::query_scalar("SELECT row_id FROM e2ee_dirty_rows ORDER BY table_name, row_id")
        .fetch_all(pool)
        .await
        .unwrap()
}

async fn waiting(pool: &SqlitePool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM e2ee_replica_pending")
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn live(pool: &SqlitePool, id: &str) -> (bool, i64) {
    sqlx::query_as(
        "SELECT (SELECT deleted_at IS NULL FROM sessions WHERE id = ?1),
                (SELECT count(*) FROM session_documents WHERE session_id = ?1 AND deleted_at IS NULL)",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn body(pool: &SqlitePool, id: &str) -> String {
    sqlx::query_scalar("SELECT body FROM session_documents WHERE id = ?")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn only_the_deletion_waits_while_it_can_be_undone() {
    let (a, b) = (test_db().await, test_db().await);
    let keys = keys("workspace-a");
    let mut head = 0;
    for db in [&a, &b] {
        configure_e2ee_cloud_authority(db.pool(), "workspace-a", Some(0))
            .await
            .unwrap();
    }
    seed(a.pool(), "waiting").await;
    upload(a.pool(), b.pool(), &keys, &mut head).await;

    sqlx::raw_sql(
        "UPDATE session_documents SET body = 'Unsent edit' WHERE id = 'waiting';
         UPDATE sessions SET title = 'Renamed' WHERE id = 'waiting-other';
         INSERT INTO session_documents (id, workspace_id, session_id) VALUES ('waiting-new', 'workspace-a', 'waiting');",
    )
    .execute(a.pool())
    .await
    .unwrap();
    let first = PendingDeletionHold::acquire("waiting");
    let second = PendingDeletionHold::acquire("waiting");
    tombstone(a.pool(), "waiting", false).await;
    assert!(
        has_pending_e2ee_dirty_rows_deferring_active_captures(a.pool(), &keys)
            .await
            .unwrap()
    );
    upload(a.pool(), b.pool(), &keys, &mut head).await;
    let held = [
        "waiting",
        "waiting-new",
        "waiting-guest",
        "waiting",
        "waiting-capture",
    ];
    assert_eq!(dirty(a.pool()).await, held);
    assert_eq!(live(b.pool(), "waiting").await, (true, 1));
    assert_eq!(body(b.pool(), "waiting").await, "Unsent edit");
    assert!(
        !has_pending_e2ee_dirty_rows_deferring_active_captures(a.pool(), &keys)
            .await
            .unwrap()
    );
    drop(first);
    sqlx::raw_sql(
        "UPDATE session_participants SET display_name = 'Sam' WHERE id = 'waiting-guest'",
    )
    .execute(a.pool())
    .await
    .unwrap();
    upload(a.pool(), b.pool(), &keys, &mut head).await;
    assert_eq!(live(b.pool(), "waiting").await, (true, 1));
    let guest: String = sqlx::query_scalar(
        "SELECT display_name FROM session_participants WHERE id = 'waiting-guest'",
    )
    .fetch_one(b.pool())
    .await
    .unwrap();
    assert_eq!(guest, "Sam");
    assert!(
        !encrypt_e2ee_replica_changes_bounded(a.pool(), &keys, 64)
            .await
            .unwrap()
            .remaining_replica_changes
    );

    drop(second);
    upload(a.pool(), b.pool(), &keys, &mut head).await;
    assert!(dirty(a.pool()).await.is_empty());
    for db in [&a, &b] {
        assert_eq!(live(db.pool(), "waiting").await, (false, 0));
    }
}

#[tokio::test]
async fn a_deletion_read_by_a_running_sync_pass_is_not_uploaded() {
    let db = test_db().await;
    let keys = keys("workspace-a");
    seed(db.pool(), "racing").await;
    encrypt_e2ee_replica_changes(db.pool(), &keys)
        .await
        .unwrap();
    tombstone(db.pool(), "racing", false).await;
    let row = load_dirty_rows(db.pool(), &keys, 1)
        .await
        .unwrap()
        .pop()
        .unwrap();
    let hold = PendingDeletionHold::acquire("racing");
    let writer = "a".repeat(32);
    let prepared = prepare_dirty_row(db.pool(), keys["workspace-a"].active(), &writer, row)
        .await
        .unwrap();
    let uploaded = persist_prepared_dirty_row_inner(db.pool(), prepared, true)
        .await
        .unwrap();
    assert_eq!(uploaded, 0);
    drop(hold);
    encrypt_e2ee_replica_changes_deferring_active_captures(db.pool(), &keys)
        .await
        .unwrap();
    assert!(dirty(db.pool()).await.is_empty());
}

#[tokio::test]
async fn edits_from_another_device_settle_while_a_deletion_can_be_undone() {
    for (change, undo, expected) in [
        ("body = 'Edited elsewhere'", true, (true, 1)),
        ("body = 'Edited elsewhere'", false, (true, 1)),
        ("deleted_at = '2098-01-01'", true, (true, 0)),
        ("deleted_at = '2098-01-01'", false, (false, 0)),
    ] {
        let (a, b) = (test_db().await, test_db().await);
        let keys = keys("workspace-a");
        let mut head = 0;
        for db in [&a, &b] {
            configure_e2ee_cloud_authority(db.pool(), "workspace-a", Some(0))
                .await
                .unwrap();
        }
        let id = "settling";
        seed(a.pool(), id).await;
        upload(a.pool(), b.pool(), &keys, &mut head).await;

        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "UPDATE session_documents SET {change}, updated_at = '2098-01-01' WHERE id = '{id}';
             UPDATE e2ee_dirty_rows SET dirtied_at_ms = 1;"
        )))
        .execute(b.pool())
        .await
        .unwrap();
        encrypt_e2ee_replica_changes(b.pool(), &keys).await.unwrap();
        let hold = PendingDeletionHold::acquire(id);
        tombstone(a.pool(), id, false).await;
        upload(b.pool(), a.pool(), &keys, &mut head).await;
        assert_eq!(waiting(a.pool()).await, 0);

        if undo {
            tombstone(a.pool(), id, true).await;
        }
        drop(hold);
        for _ in 0..2 {
            upload(a.pool(), b.pool(), &keys, &mut head).await;
            upload(b.pool(), a.pool(), &keys, &mut head).await;
        }
        for db in [&a, &b] {
            assert_eq!(live(db.pool(), id).await, expected, "{change} undo {undo}");
            assert_eq!(waiting(db.pool()).await, 0);
        }
        assert_eq!(body(a.pool(), id).await, body(b.pool(), id).await);
    }
}

#[tokio::test]
async fn tags_and_mentions_return_with_a_note_that_two_devices_deleted() {
    let (a, b, c) = (test_db().await, test_db().await, test_db().await);
    let keys = keys("workspace-a");
    let mut head = 0;
    for db in [&a, &b, &c] {
        configure_e2ee_cloud_authority(db.pool(), "workspace-a", Some(0))
            .await
            .unwrap();
    }
    let id = "linked";
    seed(a.pool(), id).await;
    let events = upload(a.pool(), b.pool(), &keys, &mut head).await;
    receive(c.pool(), &keys, &events).await;
    sqlx::raw_sql(
        "INSERT INTO session_tags (id, workspace_id, session_id, tag_id) VALUES ('tag', 'workspace-a', 'linked', 'planning');
         INSERT INTO entity_mentions (id, workspace_id, source_type, source_id) VALUES ('mention', 'workspace-a', 'session', 'linked');",
    )
    .execute(a.pool())
    .await
    .unwrap();
    let links = async || -> (Option<String>, Option<String>) {
        sqlx::query_as(
            "SELECT (SELECT deleted_at FROM session_tags), (SELECT deleted_at FROM entity_mentions)",
        )
        .fetch_one(a.pool())
        .await
        .unwrap()
    };

    tombstone_at(b.pool(), id, "2099-01-02", false).await;
    encrypt_e2ee_replica_changes(b.pool(), &keys).await.unwrap();
    let hold = PendingDeletionHold::acquire(id);
    tombstone(a.pool(), id, false).await;
    let events = upload(b.pool(), a.pool(), &keys, &mut head).await;
    tombstone(a.pool(), id, true).await;
    let replaced = Some("2099-01-02".to_string());
    assert_eq!(live(a.pool(), id).await, (false, 0));
    assert_eq!(links().await, (replaced.clone(), replaced));
    drop(hold);
    upload(a.pool(), b.pool(), &keys, &mut head).await;

    sqlx::raw_sql("UPDATE session_documents SET body = 'Edited offline' WHERE id = 'linked'")
        .execute(c.pool())
        .await
        .unwrap();
    encrypt_e2ee_replica_changes(c.pool(), &keys).await.unwrap();
    receive(c.pool(), &keys, &events).await;
    upload(c.pool(), a.pool(), &keys, &mut head).await;
    assert_eq!(live(a.pool(), id).await, (true, 1));
    assert_eq!(links().await, (None, None));
}

#[tokio::test]
async fn each_connected_account_uploads_edits_while_a_deletion_can_be_undone() {
    let db = test_db().await;
    crate::claim_cloudsync_workspace(db.pool(), "workspace-a")
        .await
        .unwrap();
    seed(db.pool(), "shared").await;
    encrypt_e2ee_replica_changes(db.pool(), &keys("workspace-a"))
        .await
        .unwrap();
    crate::connect_local_library(db.pool(), "workspace-b", "workspace-a")
        .await
        .unwrap();
    for account in ["workspace-b", "workspace-a"] {
        encrypt_e2ee_replica_changes(db.pool(), &keys(account))
            .await
            .unwrap();
    }

    let _hold = PendingDeletionHold::acquire("shared");
    sqlx::raw_sql("UPDATE sessions SET title = 'Renamed' WHERE id = 'shared'")
        .execute(db.pool())
        .await
        .unwrap();
    tombstone(db.pool(), "shared", false).await;
    for account in ["workspace-a", "workspace-b"] {
        let uploaded = encrypt_e2ee_replica_changes(db.pool(), &keys(account))
            .await
            .unwrap()
            .encrypted_fields;
        assert!(uploaded > 0, "{account}");
    }
}

async fn upload(
    source: &SqlitePool,
    target: &SqlitePool,
    keys: &HashMap<String, WorkspaceKeyring>,
    head: &mut u64,
) -> Vec<E2eeWitnessEvent> {
    let keyring = &keys["workspace-a"];
    let mut accepted = Vec::new();
    encrypt_e2ee_replica_changes_deferring_active_captures(source, keys)
        .await
        .unwrap();
    while let Some(batch) = pending_e2ee_cloud_batch(source, "workspace-a", false)
        .await
        .unwrap()
    {
        let events = super::authority::accept(source, keyring, &batch, head).await;
        accepted.extend(events);
    }
    receive(target, keys, &accepted).await;
    accepted
}

async fn receive(
    target: &SqlitePool,
    keys: &HashMap<String, WorkspaceKeyring>,
    events: &[E2eeWitnessEvent],
) {
    merge_e2ee_witness_events_with_keyring(target, &keys["workspace-a"], "workspace-a", events)
        .await
        .unwrap();
    apply_received_e2ee_replica_changes_with_witness(target, keys, true)
        .await
        .unwrap();
}
