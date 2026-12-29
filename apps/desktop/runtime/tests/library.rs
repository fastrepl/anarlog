use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use desktop_runtime::{
    CancellationToken, DocumentSnapshot, Generation, LibraryQuery, MeetingKind, Profile,
    QUEUE_CAPACITY, RenameSession, RuntimeHandle, SaveDocument, ServiceError, SessionId,
};
use serde_json::json;
use sqlx::{Connection, sqlite::SqliteConnectOptions};
use tokio::sync::oneshot;

async fn start(profile: &Profile) -> RuntimeHandle {
    let (runtime, ready) = RuntimeHandle::start(profile.clone()).unwrap();
    ready.receive().await.unwrap();
    runtime
}

#[tokio::test]
async fn a_meeting_kind_refreshes_the_library_and_an_unknown_one_reads_as_none() {
    let directory = tempfile::tempdir().unwrap();
    let profile = Profile {
        database: directory.path().join("kinds.sqlite"),
    };
    let runtime = start(&profile).await;
    let execute = |sql: &'static str| {
        runtime
            .submit(move |services| async move {
                services.executor.execute(sql.into(), vec![]).await.unwrap();
                Ok(())
            })
            .unwrap()
            .receive()
    };
    execute("INSERT INTO sessions(id,title) VALUES ('one','First')")
        .await
        .unwrap();
    let mut watch = runtime.watch_library().unwrap().receive().await.unwrap();
    watch.snapshots.borrow_and_update();
    for (sql, expected) in [
        (
            "INSERT INTO session_meeting_kinds(session_id,kind) VALUES ('one','interview')",
            Some(MeetingKind::Interview),
        ),
        (
            "UPDATE session_meeting_kinds SET kind='from-a-newer-build'",
            None,
        ),
    ] {
        execute(sql).await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), watch.snapshots.changed())
            .await
            .unwrap()
            .unwrap();
        watch.snapshots.borrow_and_update();
        let page = runtime
            .library(LibraryQuery::default(), CancellationToken::new())
            .unwrap()
            .receive()
            .await
            .unwrap();
        assert_eq!(page.items[0].meeting_kind, expected);
    }
    watch.unsubscribe().await.unwrap();
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn an_unreadable_title_does_not_stop_the_notes_list_from_refreshing() {
    let directory = tempfile::tempdir().unwrap();
    let profile = Profile {
        database: directory.path().join("damaged.sqlite"),
    };
    async fn execute(runtime: &RuntimeHandle, sql: &'static str) {
        runtime
            .submit(move |services| async move {
                services.executor.execute(sql.into(), vec![]).await.unwrap();
                Ok(())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
    }
    async fn titles(runtime: &RuntimeHandle) -> Vec<String> {
        runtime
            .library(LibraryQuery::default(), CancellationToken::new())
            .unwrap()
            .receive()
            .await
            .unwrap()
            .items
            .iter()
            .map(|item| item.title.to_string())
            .collect()
    }
    async fn stored(runtime: &RuntimeHandle) -> Vec<u8> {
        runtime
            .submit(|services| async move {
                Ok(
                    sqlx::query_scalar("SELECT title FROM sessions WHERE id='damaged'")
                        .fetch_one(services.db.pool())
                        .await
                        .unwrap(),
                )
            })
            .unwrap()
            .receive()
            .await
            .unwrap()
    }
    let runtime = start(&profile).await;
    execute(
        &runtime,
        "INSERT INTO sessions(id,title,created_at,updated_at) VALUES
         ('damaged','Roadmap','2026-01-01T00:00:00Z','2026-01-01T00:00:00Z'),
         ('healthy','Before','2026-01-02T00:00:00Z','2026-01-02T00:00:00Z'),
         ('deleted','Removed','2026-01-03T00:00:00Z','2026-01-03T00:00:00Z')",
    )
    .await;
    let damaged = SessionId("damaged".into());
    let opened = runtime
        .open_session(damaged.clone(), CancellationToken::new())
        .unwrap()
        .receive()
        .await
        .unwrap();
    let open_note = runtime
        .follow_query(
            "SELECT title FROM sessions WHERE id='damaged'".into(),
            vec![],
        )
        .unwrap()
        .receive()
        .await
        .unwrap();
    let mut watch = runtime.watch_library().unwrap().receive().await.unwrap();
    watch.snapshots.borrow_and_update();
    for (sql, expected) in [
        (
            "UPDATE sessions SET title=CAST(x'526f61646d617020ff' AS TEXT), updated_at='2027-01-01T00:00:00Z' WHERE id='damaged'",
            vec!["Removed", "Before", "Roadmap \u{fffd}"],
        ),
        (
            "UPDATE sessions SET title='After' WHERE id='healthy'",
            vec!["Removed", "After", "Roadmap \u{fffd}"],
        ),
        (
            "UPDATE sessions SET deleted_at='2026-01-04T00:00:00Z' WHERE id='deleted'",
            vec!["After", "Roadmap \u{fffd}"],
        ),
    ] {
        execute(&runtime, sql).await;
        tokio::time::timeout(std::time::Duration::from_secs(5), watch.snapshots.changed())
            .await
            .expect("the notes list was not told to refresh")
            .unwrap();
        watch.snapshots.borrow_and_update();
        assert!(watch.errors.try_recv().is_err());
        assert_eq!(titles(&runtime).await, expected);
    }
    assert!(matches!(
        runtime
            .rename_session(RenameSession {
                base: opened.summary,
                title: "Overwrite".into(),
            })
            .unwrap()
            .receive()
            .await,
        Err(ServiceError::Conflict)
    ));
    assert!(
        runtime
            .open_session(damaged, CancellationToken::new())
            .unwrap()
            .receive()
            .await
            .is_err()
    );
    open_note.unsubscribe().await.unwrap();
    watch.unsubscribe().await.unwrap();
    runtime.shutdown().await.unwrap();

    let runtime = start(&profile).await;
    let watch = runtime.watch_library().unwrap().receive().await.unwrap();
    assert_eq!(titles(&runtime).await, ["After", "Roadmap \u{fffd}"]);
    assert_eq!(stored(&runtime).await, b"Roadmap \xff");
    watch.unsubscribe().await.unwrap();
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn an_unreadable_body_or_tag_does_not_stop_the_notes_list_from_refreshing() {
    const STORED: &str = "SELECT hex(body) AS bytes FROM session_documents WHERE session_id='body'
         UNION ALL SELECT hex(name) FROM tags WHERE id='damaged'";
    let directory = tempfile::tempdir().unwrap();
    let profile = Profile {
        database: directory.path().join("damaged.sqlite"),
    };
    async fn execute(runtime: &RuntimeHandle, sql: &'static str) -> Vec<serde_json::Value> {
        runtime
            .submit(move |services| async move {
                Ok(services.executor.execute(sql.into(), vec![]).await.unwrap())
            })
            .unwrap()
            .receive()
            .await
            .unwrap()
    }
    async fn rows(runtime: &RuntimeHandle) -> Vec<(String, String, bool)> {
        runtime
            .library(LibraryQuery::default(), CancellationToken::new())
            .unwrap()
            .receive()
            .await
            .unwrap()
            .items
            .iter()
            .map(|item| {
                (
                    item.title.to_string(),
                    item.tag_line.to_string(),
                    item.has_content,
                )
            })
            .collect()
    }
    let row = |title: &str, tags: &str, has_content| (title.into(), tags.into(), has_content);
    let runtime = start(&profile).await;
    for sql in [
        "INSERT INTO sessions(id,title,created_at) VALUES
         ('body','Body','2026-01-01T00:00:00Z'),
         ('tag','Tag','2026-01-02T00:00:00Z'),
         ('healthy','Before','2026-01-03T00:00:00Z')",
        "INSERT INTO session_documents(id,session_id,body_format,body) VALUES
         ('body','body','prosemirror_json','{\"type\":\"doc\",\"content\":[{\"type\":\"paragraph\"}]}')",
        "INSERT INTO tags(id,name) VALUES ('damaged','launch'),('prep','prep')",
        "INSERT INTO session_tags(id,session_id,tag_id) VALUES ('a','tag','damaged'),('b','tag','prep')",
    ] {
        execute(&runtime, sql).await;
    }
    let mut watch = runtime.watch_library().unwrap().receive().await.unwrap();
    watch.snapshots.borrow_and_update();
    assert_eq!(
        rows(&runtime).await,
        [
            row("Before", "", false),
            row("Tag", "#launch #prep", true),
            row("Body", "", false),
        ]
    );
    for (sql, healthy, tags) in [
        (
            "UPDATE session_documents SET body=CAST(x'7b2274797065223a22646f63222c2278223a22ff227d' AS TEXT)",
            "Before",
            "#launch #prep",
        ),
        (
            "UPDATE tags SET name=CAST(x'6c61756e636820ff' AS TEXT) WHERE id='damaged'",
            "Before",
            "#launch \u{fffd} #prep",
        ),
        (
            "UPDATE sessions SET title='After' WHERE id='healthy'",
            "After",
            "#launch \u{fffd} #prep",
        ),
    ] {
        execute(&runtime, sql).await;
        tokio::time::timeout(std::time::Duration::from_secs(5), watch.snapshots.changed())
            .await
            .expect("the notes list was not told to refresh")
            .unwrap();
        watch.snapshots.borrow_and_update();
        assert!(watch.errors.try_recv().is_err());
        assert_eq!(
            rows(&runtime).await,
            [
                row(healthy, "", false),
                row("Tag", tags, true),
                row("Body", "", true),
            ]
        );
    }
    let stored = execute(&runtime, STORED).await;
    for id in ["body", "tag"] {
        assert!(
            runtime
                .open_session(SessionId(id.into()), CancellationToken::new())
                .unwrap()
                .receive()
                .await
                .is_err()
        );
    }
    watch.unsubscribe().await.unwrap();
    runtime.shutdown().await.unwrap();

    let runtime = start(&profile).await;
    assert_eq!(
        rows(&runtime).await,
        [
            row("After", "", false),
            row("Tag", "#launch \u{fffd} #prep", true),
            row("Body", "", true),
        ]
    );
    assert_eq!(execute(&runtime, STORED).await, stored);
    assert_eq!(
        stored,
        [
            json!({"bytes": "7B2274797065223A22646F63222C2278223A22FF227D"}),
            json!({"bytes": "6C61756E636820FF"}),
        ]
    );
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn opening_the_library_clears_the_kinds_of_deleted_notes() {
    let directory = tempfile::tempdir().unwrap();
    let profile = Profile {
        database: directory.path().join("kinds.sqlite"),
    };
    let runtime = start(&profile).await;
    runtime
        .submit(|services| async move {
            for sql in [
                "INSERT INTO sessions(id,deleted_at) VALUES ('kept',NULL),('deleted','2026-09-01T00:00:00Z')",
                "INSERT INTO session_meeting_kinds(session_id,kind) VALUES ('kept','interview'),('deleted','planning'),('purged','planning')",
            ] {
                services.executor.execute(sql.into(), vec![]).await.unwrap();
            }
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    runtime.shutdown().await.unwrap();

    let runtime = start(&profile).await;
    let rows = runtime
        .submit(|services| async move {
            Ok(services
                .executor
                .execute(
                    "SELECT session_id, kind FROM session_meeting_kinds".into(),
                    vec![],
                )
                .await
                .unwrap())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(rows, [json!({"session_id": "kept", "kind": "interview"})]);
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn tags_refresh_cached_pages_and_watch_without_modifying_notes() {
    let directory = tempfile::tempdir().unwrap();
    let profile = Profile {
        database: directory.path().join("tags.sqlite"),
    };
    let runtime = start(&profile).await;
    runtime.submit(|services| async move {
        for sql in [
            "INSERT INTO sessions(id,title,created_at) VALUES ('one','First','2026-09-02T00:00:00Z'),('two','Second','2026-09-01T00:00:00Z')",
            "INSERT INTO tags(id,name,deleted_at) VALUES ('a','  prep  ',NULL),('b','launch, prep',NULL),('c','prep',NULL),('d','deleted','2026-09-01'),('e','unlinked',NULL)",
            "INSERT INTO session_tags(id,session_id,tag_id,deleted_at) VALUES ('a','one','a',NULL),('b','one','b',NULL),('c','one','c',NULL),('d','one','d',NULL),('e','one','e','2026-09-01'),('f','two','b',NULL)",
        ] {
            services.executor.execute(sql.into(), vec![]).await.unwrap();
        }
        Ok(())
    }).unwrap().receive().await.unwrap();
    for (offset, expected) in [(0, "#launch, prep #prep"), (1, "#launch, prep")] {
        let page = runtime
            .library(
                LibraryQuery {
                    offset,
                    limit: 1,
                    ..Default::default()
                },
                CancellationToken::new(),
            )
            .unwrap()
            .receive()
            .await
            .unwrap();
        assert_eq!(page.items[0].tag_line.as_ref(), expected);
    }
    let mut watch = runtime.watch_library().unwrap().receive().await.unwrap();
    watch.snapshots.borrow_and_update();
    for (sql, expected) in [
        (
            "UPDATE tags SET name='a renamed' WHERE id='b'",
            "#a renamed #prep",
        ),
        (
            "UPDATE session_tags SET deleted_at='2026-09-02' WHERE id='a'",
            "#a renamed #prep",
        ),
        (
            "UPDATE tags SET deleted_at='2026-09-02' WHERE id='c'",
            "#a renamed",
        ),
        ("DELETE FROM session_tags WHERE id='b'", ""),
    ] {
        runtime
            .submit(move |services| async move {
                services.executor.execute(sql.into(), vec![]).await.unwrap();
                Ok(())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), watch.snapshots.changed())
            .await
            .unwrap()
            .unwrap();
        watch.snapshots.borrow_and_update();
        let page = runtime
            .library(LibraryQuery::default(), CancellationToken::new())
            .unwrap()
            .receive()
            .await
            .unwrap();
        assert_eq!(page.items[0].tag_line.as_ref(), expected);
        assert_eq!(page.items[0].title.as_ref(), "First");
    }
    watch.unsubscribe().await.unwrap();
    runtime.shutdown().await.unwrap();
    let runtime = start(&profile).await;
    let page = runtime
        .library(
            LibraryQuery {
                search: "Second".into(),
                ..Default::default()
            },
            CancellationToken::new(),
        )
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(page.items.len(), 1);
    assert_eq!(page.items[0].tag_line.as_ref(), "#a renamed");
    let open = runtime
        .open_session(page.items[0].id.clone(), CancellationToken::new())
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(open.summary.tag_line, page.items[0].tag_line);
    assert!(open.note.is_none());
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn new_notes_join_the_synced_library() {
    let directory = tempfile::tempdir().unwrap();
    let profile = Profile {
        database: directory.path().join("owner.sqlite"),
    };
    let runtime = start(&profile).await;
    runtime
        .submit(|services| async move {
            services
                .executor
                .execute(
                    "INSERT INTO app_settings(id, value_json) VALUES ('cloudsync_workspace_binding', '{\"workspace_id\":\"ws-1\"}')
                     ON CONFLICT(id) DO UPDATE SET value_json = excluded.value_json".into(),
                    vec![],
                )
                .await
                .unwrap();
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    let note = runtime
        .create_note("Synced".into())
        .unwrap()
        .receive()
        .await
        .unwrap();
    let mut external = sqlx::SqliteConnection::connect_with(
        &SqliteConnectOptions::new().filename(&profile.database),
    )
    .await
    .unwrap();
    let owners: (String, String, String) = sqlx::query_as(
        "SELECT s.workspace_id, s.owner_user_id, d.workspace_id
         FROM sessions s JOIN session_documents d ON d.session_id = s.id WHERE s.id = ?",
    )
    .bind(note.summary.id.0.as_ref())
    .fetch_one(&mut external)
    .await
    .unwrap();
    assert_eq!(
        owners,
        ("ws-1".to_owned(), "ws-1".to_owned(), "ws-1".to_owned())
    );
}

#[tokio::test]
async fn library_folder_projection_survives_cache_slicing_and_external_moves() {
    let directory = tempfile::tempdir().unwrap();
    let profile = Profile {
        database: directory.path().join("folders.sqlite"),
    };
    let runtime = start(&profile).await;
    let first = runtime
        .create_note("First".into())
        .unwrap()
        .receive()
        .await
        .unwrap();
    let second = runtime
        .create_note("Second".into())
        .unwrap()
        .receive()
        .await
        .unwrap();
    let mut external = sqlx::SqliteConnection::connect_with(
        &SqliteConnectOptions::new().filename(&profile.database),
    )
    .await
    .unwrap();
    for (session, date, folder) in [
        (&first, "2026-09-02T00:00:00Z", "Work/日本語"),
        (&second, "2026-09-01T00:00:00Z", "Personal"),
    ] {
        sqlx::query("UPDATE sessions SET folder_path=?,created_at=? WHERE id=?")
            .bind(folder)
            .bind(date)
            .bind(session.summary.id.0.as_ref())
            .execute(&mut external)
            .await
            .unwrap();
    }
    for (offset, session, folder) in [(0, &first, "Work/日本語"), (1, &second, "Personal")] {
        let page = runtime
            .library(
                LibraryQuery {
                    offset,
                    limit: 1,
                    ..Default::default()
                },
                CancellationToken::new(),
            )
            .unwrap()
            .receive()
            .await
            .unwrap();
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.items[0].id, session.summary.id);
        assert_eq!(page.items[0].folder_path.as_ref(), folder);
        assert_eq!(page.has_more, offset == 0);
    }
    sqlx::query("UPDATE sessions SET folder_path=? WHERE id=?")
        .bind("Archive/日本語")
        .bind(first.summary.id.0.as_ref())
        .execute(&mut external)
        .await
        .unwrap();
    let page = runtime
        .library(LibraryQuery::default(), CancellationToken::new())
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(page.items[0].folder_path.as_ref(), "Archive/日本語");
    external.close().await.unwrap();
    runtime.shutdown().await.unwrap();

    let runtime = start(&profile).await;
    let reopened = runtime
        .open_session(first.summary.id, CancellationToken::new())
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(reopened.summary.folder_path.as_ref(), "Archive/日本語");
    assert_eq!(reopened.summary.title, first.summary.title);
    assert_eq!(reopened.note.unwrap().body, first.note.unwrap().body);
    let page = runtime
        .library(
            LibraryQuery {
                search: "First".into(),
                ..Default::default()
            },
            CancellationToken::new(),
        )
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(page.items.len(), 1);
    assert_eq!(page.items[0].folder_path.as_ref(), "Archive/日本語");
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn native_notes_share_the_shipping_editors_document() {
    let directory = tempfile::tempdir().unwrap();
    let profile = Profile {
        database: directory.path().join("shared.sqlite"),
    };
    let runtime = start(&profile).await;
    let session = runtime
        .create_note("Cross-client 日本語".into())
        .unwrap()
        .receive()
        .await
        .unwrap();
    let native_body: Arc<str> = r#"{"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"Native 日本語 🚀"}]}]}"#.into();
    let saved = runtime
        .save_document(SaveDocument {
            base: session.note.unwrap(),
            body: native_body.clone(),
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    const SESSION_SELECT_SQL: &str = "
  SELECT
    sessions.id,
    sessions.owner_user_id,
    sessions.created_at,
    sessions.folder_path,
    sessions.event_json,
    sessions.title,
    sessions.locked,
    COALESCE(note.body, '') AS raw_body,
    COALESCE(note.body_format, 'prosemirror_json') AS raw_body_format,
    COALESCE(note.template_id, '') AS raw_template_id
  FROM sessions
  LEFT JOIN session_documents AS note
    ON note.id = sessions.id
    AND note.kind = 'note'
    AND note.deleted_at IS NULL
  WHERE sessions.id = ? AND sessions.deleted_at IS NULL
  LIMIT 1
";
    let id = session.summary.id.clone();
    let rows = runtime
        .submit(move |services| async move {
            services
                .executor
                .execute(SESSION_SELECT_SQL.into(), vec![json!(id)])
                .await
                .map_err(|e| ServiceError::Failed(e.to_string().into()))
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(rows[0]["raw_body"], native_body.as_ref());
    assert_eq!(rows[0]["raw_body_format"], "prosemirror_json");
    assert_eq!(saved.id.0, session.summary.id.0);

    let external_body = r#"{"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"Tauri 日本語 🚀"}]}]}"#;
    let mut other = sqlx::SqliteConnection::connect_with(
        &SqliteConnectOptions::new().filename(&profile.database),
    )
    .await
    .unwrap();
    let written = sqlx::query(
        "UPDATE session_documents SET body=?, updated_at='2026-09-21T12:00:00.000Z' WHERE id=?",
    )
    .bind(external_body)
    .bind(session.summary.id.0.as_ref())
    .execute(&mut other)
    .await
    .unwrap();
    assert_eq!(written.rows_affected(), 1);
    assert!(matches!(
        runtime
            .save_document(SaveDocument {
                base: saved,
                body: native_body
            })
            .unwrap()
            .receive()
            .await,
        Err(ServiceError::Conflict)
    ));
    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM session_documents WHERE session_id=? AND kind='note'",
    )
    .bind(session.summary.id.0.as_ref())
    .fetch_one(&mut other)
    .await
    .unwrap();
    assert_eq!(count, 1);
    other.close().await.unwrap();
    runtime.shutdown().await.unwrap();

    let runtime = start(&profile).await;
    let reopened = runtime
        .open_session(session.summary.id, CancellationToken::new())
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(reopened.note.unwrap().body.as_ref(), external_body);
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn markdown_notes_save_edits_as_prosemirror_json() {
    let directory = tempfile::tempdir().unwrap();
    let profile = Profile {
        database: directory.path().join("markdown.sqlite"),
    };
    let runtime = start(&profile).await;
    let session = runtime
        .create_note("Imported".into())
        .unwrap()
        .receive()
        .await
        .unwrap();
    let id = session.summary.id.clone();
    runtime
        .submit(move |services| async move {
            services
                .executor
                .execute(
                    "UPDATE session_documents SET body_format = 'markdown', body = '## Agenda' WHERE session_id = ?".into(),
                    vec![json!(id)],
                )
                .await
                .map_err(|e| ServiceError::Failed(e.to_string().into()))
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    let base = runtime
        .open_session(session.summary.id.clone(), CancellationToken::new())
        .unwrap()
        .receive()
        .await
        .unwrap()
        .note
        .unwrap();
    assert_eq!(base.body_format.as_ref(), "markdown");
    let body: Arc<str> = r#"{"type":"doc","content":[{"type":"heading","attrs":{"level":2},"content":[{"type":"text","text":"Agenda!"}]}]}"#.into();
    let saved = runtime
        .save_document(SaveDocument {
            base,
            body: body.clone(),
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(saved.body_format.as_ref(), "prosemirror_json");
    assert_eq!(saved.body, body);
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn library_cache_observes_other_connections_and_rollbacks() {
    let directory = tempfile::tempdir().unwrap();
    let profile = Profile {
        database: directory.path().join("cache.sqlite"),
    };
    let runtime = start(&profile).await;
    let note = runtime
        .create_note("Before".into())
        .unwrap()
        .receive()
        .await
        .unwrap();
    let read = || {
        runtime
            .library(LibraryQuery::default(), CancellationToken::new())
            .unwrap()
    };
    assert_eq!(
        read().receive().await.unwrap().items[0].title.as_ref(),
        "Before"
    );
    let mut other = sqlx::SqliteConnection::connect_with(
        &SqliteConnectOptions::new().filename(&profile.database),
    )
    .await
    .unwrap();
    sqlx::query("BEGIN").execute(&mut other).await.unwrap();
    sqlx::query("UPDATE sessions SET title='Uncommitted' WHERE id=?")
        .bind(note.summary.id.0.as_ref())
        .execute(&mut other)
        .await
        .unwrap();
    assert_eq!(
        read().receive().await.unwrap().items[0].title.as_ref(),
        "Before"
    );
    sqlx::query("ROLLBACK").execute(&mut other).await.unwrap();
    assert_eq!(
        read().receive().await.unwrap().items[0].title.as_ref(),
        "Before"
    );
    sqlx::query("UPDATE sessions SET title='External 日本語' WHERE id=?")
        .bind(note.summary.id.0.as_ref())
        .execute(&mut other)
        .await
        .unwrap();
    assert_eq!(
        read().receive().await.unwrap().items[0].title.as_ref(),
        "External 日本語"
    );
    runtime
        .create_note("Second".into())
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(read().receive().await.unwrap().items.len(), 2);
    let page = runtime
        .library(
            LibraryQuery {
                offset: 200,
                ..LibraryQuery::default()
            },
            CancellationToken::new(),
        )
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert!(page.items.is_empty() && !page.has_more);
    other.close().await.unwrap();
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_changed_summary_rolls_back_the_session_rename() {
    let directory = tempfile::tempdir().unwrap();
    let profile = Profile {
        database: directory.path().join("library.sqlite"),
    };
    let runtime = start(&profile).await;
    let session = runtime
        .create_note("Old".into())
        .unwrap()
        .receive()
        .await
        .unwrap();
    let mut db = sqlx::SqliteConnection::connect_with(
        &SqliteConnectOptions::new().filename(&profile.database),
    )
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO session_documents(id,session_id,kind,body_format,body)
         VALUES ('summary',?,'summary','markdown','# Old\n\nBody')",
    )
    .bind(session.summary.id.0.as_ref())
    .execute(&mut db)
    .await
    .unwrap();
    sqlx::query(
        "CREATE TRIGGER edit_summary AFTER UPDATE OF title ON sessions BEGIN
         UPDATE session_documents SET body = '# Old\n\nEdited' WHERE id = 'summary'; END",
    )
    .execute(&mut db)
    .await
    .unwrap();
    let result = runtime
        .rename_session(RenameSession {
            base: session.summary,
            title: "New".into(),
        })
        .unwrap()
        .receive()
        .await;
    assert!(matches!(result, Err(ServiceError::Conflict)));
    let title: String = sqlx::query_scalar("SELECT title FROM sessions")
        .fetch_one(&mut db)
        .await
        .unwrap();
    assert_eq!(title, "Old");
    db.close().await.unwrap();
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn durable_roundtrip_opaque_json_and_conflicting_writes() {
    let directory = tempfile::tempdir().unwrap();
    let profile = Profile {
        database: directory.path().join("library.sqlite"),
    };
    let runtime = start(&profile).await;
    let session = runtime
        .create_note("日本語 😀".into())
        .unwrap()
        .receive()
        .await
        .unwrap();
    let first = runtime
        .library(LibraryQuery::default(), CancellationToken::new())
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(first.items.len(), 1);
    let base = session.note.unwrap();
    let raw: Arc<str> = r#" { "type":"doc", "unknown": [1, 2], "content":[{"type":"custom","attrs":{"x":"😀"}}] } "#.into();
    let saved = runtime
        .save_document(SaveDocument {
            base: base.clone(),
            body: raw.clone(),
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(saved.body, raw);
    assert!(matches!(
        runtime
            .save_document(SaveDocument {
                base,
                body: r#"{"type":"doc"}"#.into()
            })
            .unwrap()
            .receive()
            .await,
        Err(ServiceError::Conflict)
    ));
    let renamed = runtime
        .rename_session(RenameSession {
            base: session.summary.clone(),
            title: "Updated".into(),
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert!(matches!(
        runtime
            .rename_session(RenameSession {
                base: session.summary,
                title: "Lost update".into()
            })
            .unwrap()
            .receive()
            .await,
        Err(ServiceError::Conflict)
    ));
    runtime.shutdown().await.unwrap();

    let runtime = start(&profile).await;
    let restored = runtime
        .open_session(renamed.summary.id, CancellationToken::new())
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(restored.summary.title.as_ref(), "Updated");
    assert_eq!(restored.note.unwrap().body, raw);
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn failures_preserve_original_and_deleted_documents_cannot_be_saved() {
    let directory = tempfile::tempdir().unwrap();
    let runtime = start(&Profile {
        database: directory.path().join("library.sqlite"),
    })
    .await;
    let session = runtime
        .create_note("Preserve".into())
        .unwrap()
        .receive()
        .await
        .unwrap();
    let document = session.note.unwrap();
    assert!(
        runtime
            .save_document(SaveDocument {
                base: document.clone(),
                body: "malformed".into()
            })
            .unwrap()
            .receive()
            .await
            .is_err()
    );
    let loaded = runtime
        .open_session(session.summary.id.clone(), CancellationToken::new())
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(loaded.note.unwrap().body, document.body);
    let id = document.id.clone();
    runtime
        .submit(move |services| async move {
            services
                .executor
                .execute(
                    "UPDATE session_documents SET deleted_at = 'deleted' WHERE id = ?".into(),
                    vec![json!(id)],
                )
                .await
                .map_err(|e| ServiceError::Failed(e.to_string().into()))?;
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert!(matches!(
        runtime
            .save_document(SaveDocument {
                base: document,
                body: r#"{"type":"doc"}"#.into()
            })
            .unwrap()
            .receive()
            .await,
        Err(ServiceError::Conflict)
    ));
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn bounded_queue_rejects_overflow_drains_writes_and_flushes_on_shutdown() {
    let directory = tempfile::tempdir().unwrap();
    let profile = Profile {
        database: directory.path().join("library.sqlite"),
    };
    let runtime = start(&profile).await;
    let flushed = Arc::new(AtomicBool::new(false));
    let flush_flag = flushed.clone();
    runtime
        .register_flush(Box::new(move || {
            Box::pin(async move {
                flush_flag.store(true, Ordering::Release);
                Ok(())
            })
        }))
        .unwrap()
        .receive()
        .await
        .unwrap();
    let (started_tx, started_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    let held = runtime
        .submit(move |_| async move {
            let _ = started_tx.send(());
            let _ = release_rx.await;
            Ok(())
        })
        .unwrap();
    started_rx.await.unwrap();
    let mut writes = Vec::new();
    for index in 0..QUEUE_CAPACITY {
        writes.push(
            runtime
                .create_note(format!("Queued {index}").into())
                .unwrap(),
        );
    }
    assert!(matches!(
        runtime.create_note("Overflow".into()),
        Err(ServiceError::Busy)
    ));
    let shutdown_runtime = runtime.clone();
    let shutdown = tokio::spawn(async move { shutdown_runtime.shutdown().await });
    release_tx.send(()).unwrap();
    held.receive().await.unwrap();
    drop(writes);
    shutdown.await.unwrap().unwrap();
    assert!(flushed.load(Ordering::Acquire));
    assert!(matches!(
        runtime.create_note("After shutdown".into()),
        Err(ServiceError::Closed)
    ));
    let runtime = start(&profile).await;
    let page = runtime
        .library(
            LibraryQuery {
                limit: 200,
                ..Default::default()
            },
            CancellationToken::new(),
        )
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(page.items.len(), QUEUE_CAPACITY);
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn one_free_place_reaches_one_waiter_instead_of_passing_between_them() {
    let directory = tempfile::tempdir().unwrap();
    let runtime = start(&Profile {
        database: directory.path().join("library.sqlite"),
    })
    .await;
    let hold = || {
        let (started_tx, started_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel::<()>();
        runtime
            .submit(move |_| async move {
                let _ = started_tx.send(());
                let _ = release_rx.await;
                Ok(())
            })
            .unwrap();
        (started_rx, release_tx)
    };
    let (started, release) = hold();
    started.await.unwrap();
    let (next_started, release_next) = hold();
    while runtime.flush().is_ok() {}
    let mut waiters = [
        Box::pin(runtime.queue_space()),
        Box::pin(runtime.queue_space()),
    ];
    for waiter in &mut waiters {
        assert!(futures::FutureExt::now_or_never(waiter).is_none());
    }
    release.send(()).unwrap();
    next_started.await.unwrap();
    let (space, _, others) = futures::future::select_all(waiters).await;
    space.unwrap();
    runtime.flush().unwrap();
    release_next.send(()).unwrap();
    for waiter in others {
        waiter.await.unwrap();
    }
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn cancellation_and_generation_do_not_apply_stale_reads() {
    let directory = tempfile::tempdir().unwrap();
    let runtime = start(&Profile {
        database: directory.path().join("library.sqlite"),
    })
    .await;
    let cancel = CancellationToken::new();
    cancel.cancel();
    assert!(matches!(
        runtime
            .library(LibraryQuery::default(), cancel)
            .unwrap()
            .receive()
            .await,
        Err(ServiceError::Cancelled)
    ));
    let mut generation = Generation::default();
    let old = generation.advance();
    let current = generation.advance();
    assert_ne!(old, current);
    assert_eq!(generation, current);
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn reactive_watch_initial_before_mutation_and_hard_unsubscribe() {
    let directory = tempfile::tempdir().unwrap();
    let runtime = start(&Profile {
        database: directory.path().join("library.sqlite"),
    })
    .await;
    let mut watch = runtime.watch_library().unwrap().receive().await.unwrap();
    assert_eq!(watch.snapshots.borrow_and_update().sequence, 1);
    assert!(watch.snapshots.borrow().rows.is_empty());
    runtime
        .create_note("Reactive".into())
        .unwrap()
        .receive()
        .await
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), watch.snapshots.changed())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(watch.snapshots.borrow().rows.len(), 1);
    let receiver = watch.snapshots.clone();
    watch.unsubscribe().await.unwrap();
    let sequence = receiver.borrow().sequence;
    runtime
        .create_note("After unsubscribe".into())
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(receiver.borrow().sequence, sequence);
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn malformed_legacy_content_is_returned_without_replacement() {
    let directory = tempfile::tempdir().unwrap();
    let runtime = start(&Profile {
        database: directory.path().join("new-profile/library.sqlite"),
    })
    .await;
    let session = runtime
        .create_note("Legacy".into())
        .unwrap()
        .receive()
        .await
        .unwrap();
    let id = session.note.unwrap().id;
    let raw = "{ invalid legacy text 日本語";
    runtime.submit(move |services| async move {
        services.executor.execute(
            "UPDATE session_documents SET body = ?, body_format = 'custom_format' WHERE id = ?".into(),
            vec![json!(raw), json!(id)],
        ).await.map_err(|e| ServiceError::Failed(e.to_string().into()))?;
        Ok(())
    }).unwrap().receive().await.unwrap();
    let opened = runtime
        .open_session(session.summary.id, CancellationToken::new())
        .unwrap()
        .receive()
        .await
        .unwrap();
    let document = opened.note.unwrap();
    assert_eq!(document.body.as_ref(), raw);
    assert_eq!(document.body_format.as_ref(), "custom_format");
    assert!(matches!(
        runtime
            .save_document(SaveDocument {
                base: document,
                body: r#"{"type":"doc"}"#.into(),
            })
            .unwrap()
            .receive()
            .await,
        Err(ServiceError::Unsupported(_))
    ));
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn watch_admission_is_bounded_and_released_by_unsubscribe() {
    let directory = tempfile::tempdir().unwrap();
    let runtime = start(&Profile {
        database: directory.path().join("library.sqlite"),
    })
    .await;
    let mut watches = Vec::new();
    for _ in 0..desktop_runtime::MAX_WATCHES {
        watches.push(runtime.watch_library().unwrap().receive().await.unwrap());
    }
    assert!(matches!(
        runtime.watch_library().unwrap().receive().await,
        Err(ServiceError::Busy)
    ));
    watches.pop().unwrap().unsubscribe().await.unwrap();
    runtime
        .watch_library()
        .unwrap()
        .receive()
        .await
        .unwrap()
        .unsubscribe()
        .await
        .unwrap();
    for watch in watches {
        watch.unsubscribe().await.unwrap();
    }
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn note_watches_stay_current_without_a_slot_and_take_one_when_it_is_released() {
    let directory = tempfile::tempdir().unwrap();
    let runtime = start(&Profile {
        database: directory.path().join("library.sqlite"),
    })
    .await;
    let note = runtime
        .create_note("Before".into())
        .unwrap()
        .receive()
        .await
        .unwrap();
    let document = note.note.unwrap();
    let mut taken = Vec::new();
    for _ in 0..desktop_runtime::MAX_WATCHES {
        taken.push(runtime.watch_library().unwrap().receive().await.unwrap());
    }

    let mut title = runtime
        .follow_query("SELECT title FROM sessions".into(), vec![])
        .unwrap()
        .receive()
        .await
        .unwrap();
    let mut body = runtime
        .watch_document_by_id(document.id.clone())
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(
        title.snapshots.borrow_and_update().rows[0]["title"],
        "Before"
    );
    assert_eq!(
        body.snapshots.borrow_and_update().rows[0]["body"],
        document.body.as_ref()
    );

    let write = async |text: &'static str| {
        runtime
            .submit(move |services| async move {
                for sql in [
                    "UPDATE sessions SET title = ?",
                    "UPDATE session_documents SET body = ?",
                ] {
                    services
                        .executor
                        .execute(sql.into(), vec![json!(text)])
                        .await
                        .map_err(|error| ServiceError::Failed(error.to_string().into()))?;
                }
                Ok(())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
    };
    let reads = async |watch: &mut desktop_runtime::QueryWatch, field: &str, text: &str| {
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            watch
                .snapshots
                .wait_for(|snapshot| snapshot.rows[0][field] == text),
        )
        .await
        .unwrap()
        .unwrap();
    };
    write("Waiting").await;
    reads(&mut title, "title", "Waiting").await;
    reads(&mut body, "body", "Waiting").await;
    assert!(matches!(
        runtime.watch_library().unwrap().receive().await,
        Err(ServiceError::Busy)
    ));

    for _ in 0..2 {
        taken.pop().unwrap().unsubscribe().await.unwrap();
    }
    write("Live").await;
    reads(&mut title, "title", "Live").await;
    reads(&mut body, "body", "Live").await;
    assert!(matches!(
        runtime.watch_library().unwrap().receive().await,
        Err(ServiceError::Busy)
    ));

    title.unsubscribe().await.unwrap();
    body.unsubscribe().await.unwrap();
    for _ in 0..2 {
        taken.push(runtime.watch_library().unwrap().receive().await.unwrap());
    }
    let _waiting = runtime
        .follow_query("SELECT title FROM sessions".into(), vec![])
        .unwrap()
        .receive()
        .await
        .unwrap();
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn whole_library_orders_by_event_start_in_either_direction() {
    let directory = tempfile::tempdir().unwrap();
    let runtime = start(&Profile {
        database: directory.path().join("order.sqlite"),
    })
    .await;
    runtime.submit(|services| async move {
        for sql in [
            "INSERT INTO events(id,tracking_id_event,calendar_id,started_at,ended_at) VALUES
                ('linked','t1','c1','2026-08-01T09:00:00Z','2026-08-01T10:00:00Z'),
                ('resynced','t2','c2','2026-09-20T09:00:00Z','2026-09-20T09:30:00Z')",
            "INSERT INTO sessions(id,title,created_at,event_id,event_json) VALUES
                ('plain','Plain','2026-09-01T00:00:00Z','',''),
                ('linked','Linked','2026-09-05T00:00:00Z','linked','{\"tracking_id\":\"t1\",\"calendar_id\":\"c1\",\"started_at\":\"2026-01-01T00:00:00Z\"}'),
                ('saved','Saved','2026-09-03T00:00:00Z','','{\"tracking_id\":\"gone\",\"calendar_id\":\"c9\",\"started_at\":\"2026-09-10T00:00:00Z\",\"ended_at\":\"2026-09-10T01:00:00Z\"}'),
                ('tracked','Tracked','2026-09-02T00:00:00Z','old-id','{\"tracking_id\":\"t2\",\"calendar_id\":\"c2\",\"started_at\":\"2026-01-01T00:00:00Z\"}'),
                ('broken','Broken','2026-08-15T00:00:00Z','','not json')",
        ] {
            services.executor.execute(sql.into(), vec![]).await.unwrap();
        }
        Ok(())
    }).unwrap().receive().await.unwrap();
    let ids = |oldest: bool, offset: u32, limit: u32| {
        let runtime = runtime.clone();
        async move {
            let page = runtime
                .library(
                    LibraryQuery {
                        offset,
                        limit,
                        oldest,
                        ..Default::default()
                    },
                    CancellationToken::new(),
                )
                .unwrap()
                .receive()
                .await
                .unwrap();
            let ids = page
                .items
                .iter()
                .map(|item| item.id.0.to_string())
                .collect::<Vec<_>>();
            (ids, page)
        }
    };
    let newest = ["tracked", "saved", "plain", "broken", "linked"];
    let (all, page) = ids(false, 0, u32::MAX).await;
    assert_eq!(all, newest);
    assert!(!page.has_more);
    let tracked = &page.items[0];
    assert_eq!(
        (tracked.event_start.as_ref(), tracked.event_end.as_ref()),
        ("2026-09-20T09:00:00Z", "2026-09-20T09:30:00Z")
    );
    assert_eq!(page.items[1].starts_at(), "2026-09-10T00:00:00Z");
    assert_eq!(page.items[2].starts_at(), "2026-09-01T00:00:00Z");
    let mut oldest = newest;
    oldest.reverse();
    assert_eq!(ids(true, 0, u32::MAX).await.0, oldest);
    let (cached, page) = ids(true, 1, 2).await;
    assert_eq!(cached, oldest[1..3]);
    assert!(page.has_more);
    let opened = runtime
        .open_session(
            desktop_runtime::SessionId("linked".into()),
            CancellationToken::new(),
        )
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(opened.summary.starts_at(), "2026-08-01T09:00:00Z");
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_calendar_colour_change_refreshes_its_linked_notes() {
    let directory = tempfile::tempdir().unwrap();
    let runtime = start(&Profile {
        database: directory.path().join("colour.sqlite"),
    })
    .await;
    let run = |sql: &'static str| {
        let runtime = runtime.clone();
        async move {
            runtime
                .submit(move |services| async move {
                    services.executor.execute(sql.into(), vec![]).await.unwrap();
                    Ok(())
                })
                .unwrap()
                .receive()
                .await
                .unwrap();
        }
    };
    run("INSERT INTO calendars(id,name,enabled,color) VALUES ('work','Work',1,'#3b82f6')").await;
    run("INSERT INTO events(id,calendar_id,started_at,ended_at) VALUES ('standup','work','2026-09-01T09:00:00Z','2026-09-01T09:30:00Z')").await;
    run("INSERT INTO sessions(id,title,created_at,event_id) VALUES ('note','Standup','2026-09-01T00:00:00Z','standup')").await;
    let colour = || {
        let runtime = runtime.clone();
        async move {
            runtime
                .library(LibraryQuery::default(), CancellationToken::new())
                .unwrap()
                .receive()
                .await
                .unwrap()
                .items[0]
                .event_color
                .to_string()
        }
    };
    assert_eq!(colour().await, "#3b82f6");
    let mut watch = runtime.watch_library().unwrap().receive().await.unwrap();
    watch.snapshots.borrow_and_update();
    run("UPDATE calendars SET color='#ef4444' WHERE id='work'").await;
    tokio::time::timeout(std::time::Duration::from_secs(5), watch.snapshots.changed())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(colour().await, "#ef4444");
    watch.unsubscribe().await.unwrap();
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_missing_memo_is_created_by_its_first_save_and_never_overwritten() {
    let directory = tempfile::tempdir().unwrap();
    let profile = Profile {
        database: directory.path().join("memo.sqlite"),
    };
    let runtime = start(&profile).await;
    let execute = |sql: &'static str, params: Vec<serde_json::Value>| {
        runtime
            .submit(move |services| async move {
                services
                    .executor
                    .execute(sql.into(), params)
                    .await
                    .map_err(|e| ServiceError::Failed(e.to_string().into()))
            })
            .unwrap()
            .receive()
    };
    execute(
        "INSERT INTO sessions (id, title) VALUES ('bare', 'Bare'), ('gone', 'Gone')",
        vec![],
    )
    .await
    .unwrap();
    let open = |id: &str| {
        runtime
            .open_session(SessionId(id.into()), CancellationToken::new())
            .unwrap()
            .receive()
    };
    assert!(open("bare").await.unwrap().note.is_none());
    let unsaved = DocumentSnapshot::unsaved_note(SessionId("bare".into()));
    let save = |base: DocumentSnapshot, text: &str| {
        let body = json!({"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":text}]}]});
        runtime
            .save_document(SaveDocument {
                base,
                body: body.to_string().into(),
            })
            .unwrap()
            .receive()
    };
    let created = save(unsaved.clone(), "first").await.unwrap();
    assert_eq!(created.id.0.as_ref(), "bare");
    assert!(!created.is_unsaved());
    assert_eq!(open("bare").await.unwrap().note.unwrap().body, created.body);
    assert!(matches!(
        save(unsaved, "stale").await,
        Err(ServiceError::Conflict)
    ));
    assert_eq!(open("bare").await.unwrap().note.unwrap().body, created.body);
    let next = save(created, "second").await.unwrap();
    assert!(next.body.contains("second"));
    execute(
        "UPDATE sessions SET deleted_at = '2026-01-01T00:00:00Z' WHERE id = 'gone'",
        vec![],
    )
    .await
    .unwrap();
    assert!(matches!(
        save(
            DocumentSnapshot::unsaved_note(SessionId("gone".into())),
            "x"
        )
        .await,
        Err(ServiceError::Conflict)
    ));
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn library_tracks_has_content_across_notes_transcripts_and_watches_saves() {
    let directory = tempfile::tempdir().unwrap();
    let runtime = start(&Profile {
        database: directory.path().join("content.sqlite"),
    })
    .await;
    runtime
        .submit(|services| async move {
            for sql in [
                "INSERT INTO sessions(id,title,event_id,event_json,owner_user_id) VALUES
                    ('empty-event','DEFCON 1','ev-1','{\"started_at\":\"2026-08-01T10:00:00Z\"}','me'),
                    ('empty-transcript','Sync','ev-2','{\"started_at\":\"2026-08-01T11:00:00Z\"}','me'),
                    ('spoken','Standup','ev-3','{\"started_at\":\"2026-08-01T12:00:00Z\"}','me'),
                    ('image-only','Design','ev-4','{\"started_at\":\"2026-08-01T13:00:00Z\"}','me'),
                    ('summarized','Review','ev-5','{\"started_at\":\"2026-08-01T14:00:00Z\"}','me')",
                "INSERT INTO session_documents(id,session_id,kind,body_format,body) VALUES
                    ('empty-event','empty-event','note','prosemirror_json','{\"type\":\"doc\",\"content\":[{\"type\":\"paragraph\"}]}'),
                    ('image-only','image-only','note','prosemirror_json','{\"type\":\"doc\",\"content\":[{\"type\":\"image\",\"attrs\":{\"src\":\"a.png\"}}]}'),
                    ('sum-1','summarized','summary','prosemirror_json','{\"type\":\"doc\",\"content\":[{\"type\":\"paragraph\"}]}')",
                "INSERT INTO transcripts(id,session_id,words_json,memo) VALUES
                    ('t-empty','empty-transcript','[]',''),
                    ('t-spoken','spoken','[{\"text\":\"hello\"}]','')",
                "INSERT INTO session_participants(id,session_id,human_id,source) VALUES
                    ('p-auto','empty-event','alice','auto')",
            ] {
                services.executor.execute(sql.into(), vec![]).await.unwrap();
            }
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();

    let by_id = |page: &desktop_runtime::LibraryPage, id: &str| {
        page.items
            .iter()
            .find(|item| item.id.0.as_ref() == id)
            .unwrap()
            .clone()
    };
    let page = runtime
        .library(LibraryQuery::default(), CancellationToken::new())
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert!(by_id(&page, "empty-event").has_event);
    assert!(!by_id(&page, "empty-event").has_content);
    assert!(!by_id(&page, "empty-transcript").has_content);
    assert!(by_id(&page, "spoken").has_content);
    assert!(by_id(&page, "image-only").has_content);
    assert!(by_id(&page, "summarized").has_content);

    let mut watch = runtime.watch_library().unwrap().receive().await.unwrap();
    watch.snapshots.borrow_and_update();
    let opened = runtime
        .open_session(SessionId("empty-event".into()), CancellationToken::new())
        .unwrap()
        .receive()
        .await
        .unwrap();
    runtime
        .save_document(SaveDocument {
            base: opened.note.unwrap(),
            body: r#"{"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"Action items"}]}]}"#.into(),
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), watch.snapshots.changed())
        .await
        .unwrap()
        .unwrap();
    let updated = runtime
        .library(LibraryQuery::default(), CancellationToken::new())
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert!(by_id(&updated, "empty-event").has_content);

    watch.unsubscribe().await.unwrap();
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_document_try_does_not_wait_for_the_lock_or_change_later_waits() {
    let directory = tempfile::tempdir().unwrap();
    let profile = Profile {
        database: directory.path().join("try.sqlite"),
    };
    let runtime = start(&profile).await;
    let session = runtime
        .create_note("Try".into())
        .unwrap()
        .receive()
        .await
        .unwrap();
    let base = session.note.unwrap();
    let body: Arc<str> = r#"{"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"typed"}]}]}"#.into();
    let attempt = || {
        runtime
            .try_save_document(SaveDocument {
                base: base.clone(),
                body: body.clone(),
            })
            .unwrap()
            .receive()
    };
    let execute = |sql: &'static str| {
        runtime
            .submit(move |services| async move {
                Ok(services.executor.execute(sql.into(), vec![]).await.unwrap())
            })
            .unwrap()
            .receive()
    };
    const WAIT: &str = "PRAGMA busy_timeout";
    let wait = execute(WAIT).await.unwrap();
    let mut other = sqlx::SqliteConnection::connect_with(
        &SqliteConnectOptions::new().filename(&profile.database),
    )
    .await
    .unwrap();

    sqlx::raw_sql("BEGIN IMMEDIATE")
        .execute(&mut other)
        .await
        .unwrap();
    assert!(matches!(attempt().await, Err(ServiceError::NotStarted(_))));
    let refused = runtime
        .submit(|services| async move {
            let attempt = services
                .executor
                .try_execute_write("DELETE FROM sessions".into(), vec![]);
            Ok(tokio::time::timeout(std::time::Duration::from_secs(4), attempt).await)
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert!(refused.expect("the try must not wait").is_err());
    assert_eq!(execute(WAIT).await.unwrap(), wait);
    sqlx::raw_sql("ROLLBACK").execute(&mut other).await.unwrap();

    execute(
        "CREATE TRIGGER broken AFTER UPDATE ON session_documents
         BEGIN SELECT RAISE(ABORT, 'database is locked'); END",
    )
    .await
    .unwrap();
    assert!(matches!(attempt().await, Err(ServiceError::Failed(_))));
    assert_eq!(execute(WAIT).await.unwrap(), wait);
    execute("DROP TRIGGER broken").await.unwrap();

    assert_eq!(attempt().await.unwrap().body, body);
    assert_eq!(execute(WAIT).await.unwrap(), wait);
    runtime.shutdown().await.unwrap();
}
