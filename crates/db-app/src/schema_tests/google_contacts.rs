use super::*;

async fn shown(db: &Db, account: &str) -> Vec<String> {
    sqlx::query_scalar("SELECT name FROM local_google_contacts WHERE account_id = ? ORDER BY name")
        .bind(account)
        .fetch_all(db.pool())
        .await
        .unwrap()
}

async fn import(db: &Db, account: &str, connection: &str, names: &[&str]) {
    begin(db, account, connection, "import").await;
    assert!(finish(db, account, "import", names).await);
}

async fn begin(db: &Db, account: &str, connection: &str, import: &str) {
    let mut conn = db.pool().acquire().await.unwrap();
    begin_google_contacts_import(&mut conn, account, connection, import)
        .await
        .unwrap();
}

async fn finish(db: &Db, account: &str, import: &str, names: &[&str]) -> bool {
    let contacts = names
        .iter()
        .map(|name| GoogleContactRow {
            resource_name: format!("people/{name}"),
            name: (*name).into(),
            emails_json: "[]".into(),
            ..Default::default()
        })
        .collect::<Vec<_>>();
    finish_google_contacts_import(
        db.pool(),
        account,
        import,
        &contacts,
        "2026-12-30T00:00:00Z",
        || true,
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn google_contacts_never_enter_synced_or_encrypted_tables() {
    let db = test_db().await;
    import(&db, "account-a", "connection-a", &["Ada"]).await;
    for table in ["local_google_contacts", "local_google_contact_sources"] {
        assert!(
            !cloudsync_table_registry()
                .iter()
                .any(|entry| entry.table_name == table)
        );
        assert!(!E2EE_DOMAIN_TABLES.contains(&table));
    }
    let leaked: i64 = sqlx::query_scalar(
        "SELECT (SELECT COUNT(*) FROM humans) + (SELECT COUNT(*) FROM organizations)
              + (SELECT COUNT(*) FROM e2ee_dirty_rows) + (SELECT COUNT(*) FROM search_index_dirty)",
    )
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(leaked, 0);
}

#[tokio::test]
async fn an_import_that_a_disconnect_or_newer_import_overtook_writes_nothing() {
    let db = test_db().await;
    begin(&db, "account-a", "connection-a", "late").await;
    delete_google_contacts(db.pool(), "account-a", None, || true)
        .await
        .unwrap();
    assert!(!finish(&db, "account-a", "late", &["Ada"]).await);
    assert!(shown(&db, "account-a").await.is_empty());

    begin(&db, "account-a", "connection-a", "older").await;
    begin(&db, "account-a", "connection-a", "newer").await;
    assert!(finish(&db, "account-a", "newer", &["Grace"]).await);
    assert!(!finish(&db, "account-a", "older", &["Ada"]).await);
    assert_eq!(shown(&db, "account-a").await, ["Grace"]);
    import(&db, "account-a", "connection-a", &["Linus"]).await;
    assert_eq!(shown(&db, "account-a").await, ["Linus"]);
}

#[tokio::test]
async fn contacts_are_dropped_for_other_accounts_and_closed_connections() {
    let db = test_db().await;
    import(&db, "account-a", "connection-a", &["Ada"]).await;
    import(&db, "account-b", "connection-b", &["Grace"]).await;
    let stored = retain_google_contacts(db.pool(), "account-b", || false)
        .await
        .unwrap();
    assert_eq!(stored, Some(("connection-b".into(), "import".into())));
    assert_eq!(shown(&db, "account-a").await, ["Ada"]);
    retain_google_contacts(db.pool(), "account-b", || true)
        .await
        .unwrap();
    assert!(shown(&db, "account-a").await.is_empty());
    for (import, applies, left) in [
        ("earlier import of the same connection", true, vec!["Grace"]),
        ("import", false, vec!["Grace"]),
        ("import", true, vec![]),
    ] {
        delete_google_contacts(db.pool(), "account-b", Some(import), || applies)
            .await
            .unwrap();
        assert_eq!(shown(&db, "account-b").await, left);
    }
}

#[tokio::test]
async fn deleted_google_contacts_leave_no_text_in_the_database_file() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("library.sqlite");
    let db = Db::open(anlg_db_core::DbOpenOptions {
        storage: anlg_db_core::DbStorage::Local(&path),
        cloudsync_enabled: false,
        journal_mode_wal: true,
        foreign_keys: true,
        max_connections: Some(2),
    })
    .await
    .unwrap();
    prepare_schema(&db).await.unwrap();
    import(&db, "account-a", "connection-a", &["Zyxwvut Qponmlk"]).await;
    delete_google_contacts(db.pool(), "account-a", None, || true)
        .await
        .unwrap();
    for file in std::fs::read_dir(directory.path()).unwrap() {
        let bytes = std::fs::read(file.unwrap().path()).unwrap();
        assert!(!bytes.windows(15).any(|text| text == b"Zyxwvut Qponmlk"));
    }
}
