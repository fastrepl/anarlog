use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    sync::Arc,
    thread,
    time::Duration,
};

use anlg_calendar::CalendarProviderType;
use desktop_runtime::{CancellationToken, LibraryQuery, Profile, RuntimeHandle, ServiceError};
use futures::future::BoxFuture;
use serde_json::{Value, json};

use super::{
    calendar::{AccessToken, CalendarAuth, CalendarService, CalendarSyncIssue},
    data,
    export::{self, ExportOptions, Format},
    storage::PreparedMove,
};

struct FixtureAuth;
impl CalendarAuth for FixtureAuth {
    fn token(
        &self,
        _: CancellationToken,
    ) -> BoxFuture<'static, desktop_runtime::Result<AccessToken>> {
        Box::pin(async { Ok(AccessToken::new("fixture-token".into())) })
    }
    fn connect(
        &self,
        _: CalendarProviderType,
        _: CancellationToken,
    ) -> BoxFuture<'static, desktop_runtime::Result<()>> {
        Box::pin(async { Ok(()) })
    }
    fn disconnect(
        &self,
        _: CalendarProviderType,
        _: String,
        _: CancellationToken,
    ) -> BoxFuture<'static, desktop_runtime::Result<()>> {
        Box::pin(async { Ok(()) })
    }
}

#[tokio::test]
async fn calendar_uses_typed_auth_and_fetches_all_event_pages() {
    let root = tempfile::tempdir().unwrap();
    let runtime = runtime(root.path()).await;
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let service = CalendarService::new(
        format!("http://{}", listener.local_addr().unwrap()).into(),
        Arc::new(FixtureAuth),
    );
    let server = thread::spawn(move || {
        let replies = [
            (
                "/nango/connections",
                json!({"connections":[{"integration_id":"google-calendar","connection_id":"google-1"},{"integration_id":"outlook","connection_id":"outlook-1"}]}),
            ),
            (
                "/calendar/google/list-calendars",
                json!({"items":[{"id":"calendar","summary":"日本語","accessRole":"owner"}]}),
            ),
            (
                "/calendar/google/list-events",
                json!({"items":[],"nextPageToken":"page-two"}),
            ),
            (
                "/calendar/google/list-events",
                json!({"items":[
                    {"id":"event","summary":"Meeting","organizer":{"email":"me@example.com","self":true},"start":{"dateTime":"2026-09-21T09:00:00Z"},"end":{"dateTime":"2026-09-21T10:00:00Z"}},
                    {"id":"declined","summary":"Declined","attendees":[{"email":"me@example.com","self":true,"responseStatus":"declined"}],"start":{"dateTime":"2026-09-21T11:00:00Z"},"end":{"dateTime":"2026-09-21T12:00:00Z"}}
                ]}),
            ),
        ];
        for (index, (path, response)) in replies.into_iter().enumerate() {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let mut reader = BufReader::new(socket.try_clone().unwrap());
            let mut first = String::new();
            reader.read_line(&mut first).unwrap();
            assert!(first.contains(path));
            let mut authorized = false;
            let mut length = 0;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" || line.is_empty() {
                    break;
                }
                if line.to_ascii_lowercase().starts_with("authorization:") {
                    authorized = line.trim().ends_with("Bearer fixture-token");
                }
                if let Some((_, value)) = line
                    .to_ascii_lowercase()
                    .strip_prefix("content-length")
                    .and_then(|line| line.split_once(':'))
                {
                    length = value.trim().parse::<usize>().unwrap();
                }
            }
            assert!(authorized);
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            if index == 3 {
                assert_eq!(
                    serde_json::from_slice::<Value>(&body).unwrap()["page_token"],
                    "page-two"
                );
            }
            let body = response.to_string();
            write!(socket,"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).unwrap();
        }
    });
    let connections = service.connections(CancellationToken::new()).await.unwrap();
    assert_eq!(connections[0].connection_ids, vec!["google-1"]);
    assert_eq!(connections[1].connection_ids, vec!["outlook-1"]);
    let calendars = service
        .discover(
            &runtime,
            CalendarProviderType::Google,
            "google-1".into(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(calendars[0]["name"], "日本語");
    let id = calendars[0]["id"].as_str().unwrap().to_owned();
    service
        .toggle(&runtime, id.clone(), CancellationToken::new())
        .await
        .unwrap();
    let events = runtime
        .submit(|services| async move {
            services
                .executor
                .execute("SELECT * FROM events".into(), vec![])
                .await
                .map_err(super::failure)
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["title"], "Meeting");
    assert_eq!(events[0]["calendar_id"], id);
    assert!(events[0]["deleted_at"].is_null());
    // Declined events are not kept; the attendance seen now gates automatic recording.
    let attendance = events[0]["attendance_json"].as_str().unwrap();
    assert!(attendance.contains(r#""self_status":"organizer""#));
    assert!(
        crate::meeting::schedule::attendance::decide(
            Some(attendance),
            chrono::Utc::now().timestamp_millis()
        )
        .eligible()
    );
    service
        .toggle(&runtime, id, CancellationToken::new())
        .await
        .unwrap();
    let events = runtime
        .submit(|services| async move {
            services
                .executor
                .execute("SELECT * FROM events".into(), vec![])
                .await
                .map_err(super::failure)
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert!(events[0]["deleted_at"].as_str().is_some());
    assert_eq!(
        service.meeting_link("Meet https://meet.google.com/abc-defg-hij"),
        Some("https://meet.google.com/abc-defg-hij".into())
    );
    server.join().unwrap();
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    assert!(matches!(
        service.connections(cancelled).await,
        Err(ServiceError::Cancelled)
    ));
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn calendar_sync_keeps_healthy_calendars_syncing_and_preserves_cached_events_on_failure() {
    let root = tempfile::tempdir().unwrap();
    let runtime = runtime(root.path()).await;
    let range_from = "2026-09-20T00:00:00Z".parse().unwrap();
    let range_to = "2026-09-25T00:00:00Z".parse().unwrap();
    runtime
        .submit(|services| async move {
            for sql in [
                "INSERT INTO calendars (id, tracking_id_calendar, name, enabled, provider, source, color, connection_id) VALUES ('cal-1-ok', 'track-ok', 'Healthy', 1, 'google', 'me@example.com', '#4285f4', 'google-1')",
                "INSERT INTO calendars (id, tracking_id_calendar, name, enabled, provider, source, color, connection_id) VALUES ('cal-2-flaky', 'track-flaky', 'Flaky', 1, 'google', 'me@example.com', '#ea4335', 'google-1')",
                "INSERT INTO events (id, tracking_id_event, calendar_id, title, started_at, ended_at, provider) VALUES ('evt-cached', 'track-cached', 'cal-2-flaky', 'Cached', '2026-09-21T14:00:00Z', '2026-09-21T15:00:00Z', 'google')",
            ] {
                services
                    .executor
                    .execute(sql.into(), vec![])
                    .await
                    .map_err(super::failure)?;
            }
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let service = CalendarService::new(
        format!("http://{}", listener.local_addr().unwrap()).into(),
        Arc::new(FixtureAuth),
    );
    let server = thread::spawn(move || {
        let replies = [
            // Pass 1: Outlook mailbox unavailable, Google discovers both, cal-1-ok succeeds, cal-2-flaky fails.
            (
                "/calendar/outlook/list-calendars",
                "424 Failed Dependency",
                json!({"error":{"code":"outlook_mailbox_unavailable","message":"mailbox inactive"}}),
            ),
            (
                "/calendar/google/list-calendars",
                "200 OK",
                json!({"items":[
                    {"id":"track-ok","summary":"Healthy","accessRole":"owner"},
                    {"id":"track-flaky","summary":"Flaky","accessRole":"owner"}
                ]}),
            ),
            (
                "/calendar/google/list-events",
                "200 OK",
                json!({"items":[
                    {"id":"track-fresh","summary":"Fresh","start":{"dateTime":"2026-09-21T09:00:00Z"},"end":{"dateTime":"2026-09-21T10:00:00Z"}}
                ]}),
            ),
            (
                "/calendar/google/list-events",
                "500 Internal Server Error",
                json!({"error":"upstream failed"}),
            ),
            // Pass 2: Outlook and both Google calendars recover.
            (
                "/calendar/outlook/list-calendars",
                "200 OK",
                json!({"value":[]}),
            ),
            (
                "/calendar/google/list-calendars",
                "200 OK",
                json!({"items":[
                    {"id":"track-ok","summary":"Healthy","accessRole":"owner"},
                    {"id":"track-flaky","summary":"Flaky","accessRole":"owner"}
                ]}),
            ),
            (
                "/calendar/google/list-events",
                "200 OK",
                json!({"items":[
                    {"id":"track-fresh","summary":"Fresh","start":{"dateTime":"2026-09-21T09:00:00Z"},"end":{"dateTime":"2026-09-21T10:00:00Z"}}
                ]}),
            ),
            (
                "/calendar/google/list-events",
                "200 OK",
                json!({"items":[
                    {"id":"track-recovered","summary":"Recovered","start":{"dateTime":"2026-09-21T16:00:00Z"},"end":{"dateTime":"2026-09-21T17:00:00Z"}}
                ]}),
            ),
        ];
        for (expected_path, status, response) in replies {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let mut reader = BufReader::new(socket.try_clone().unwrap());
            let mut first = String::new();
            reader.read_line(&mut first).unwrap();
            assert!(
                first.contains(expected_path),
                "expected {expected_path}, got {first}"
            );
            let mut length = 0;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" || line.is_empty() {
                    break;
                }
                if let Some((_, value)) = line
                    .to_ascii_lowercase()
                    .strip_prefix("content-length")
                    .and_then(|line| line.split_once(':'))
                {
                    length = value.trim().parse::<usize>().unwrap();
                }
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            let body = response.to_string();
            write!(
                socket,
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        }
    });

    let accounts = vec![
        (CalendarProviderType::Outlook, "outlook-1".to_owned()),
        (CalendarProviderType::Google, "google-1".to_owned()),
    ];
    service
        .sync_accounts(
            &runtime,
            accounts.clone(),
            Some((range_from, range_to)),
            CancellationToken::new(),
        )
        .await
        .unwrap();

    assert_eq!(
        service.sync_issue(CalendarProviderType::Outlook, "outlook-1"),
        Some(CalendarSyncIssue::OutlookMailboxUnavailable)
    );
    assert_eq!(
        service.sync_issue(CalendarProviderType::Google, "google-1"),
        Some(CalendarSyncIssue::SyncFailed)
    );
    let live_titles = |runtime: &RuntimeHandle| {
        let runtime = runtime.clone();
        async move {
            let rows = runtime
                .submit(|services| async move {
                    services
                        .executor
                        .execute(
                            "SELECT title FROM events WHERE deleted_at IS NULL ORDER BY title"
                                .into(),
                            vec![],
                        )
                        .await
                        .map_err(super::failure)
                })
                .unwrap()
                .receive()
                .await
                .unwrap();
            rows.into_iter()
                .map(|row| row["title"].as_str().unwrap().to_owned())
                .collect::<Vec<_>>()
        }
    };
    assert_eq!(live_titles(&runtime).await, ["Cached", "Fresh"]);

    service
        .sync_accounts(
            &runtime,
            accounts,
            Some((range_from, range_to)),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(service.sync_issues().is_empty());
    assert_eq!(live_titles(&runtime).await, ["Fresh", "Recovered"]);

    // Discovery success clears only connection-level issues and preserves unresolved per-calendar
    // failures for still-enabled calendars outside page 1 (25th calendar).
    let mut discovered_page = (1..=25)
        .map(|i| json!({"id": format!("cal-{i:02}"), "enabled": true}))
        .collect::<Vec<_>>();
    discovered_page.push(json!({"id": "cal-disabled", "enabled": false}));
    service.set_discovery_issue(
        CalendarProviderType::Google,
        "google-1",
        Some(CalendarSyncIssue::ReconnectRequired),
    );
    service.set_calendar_issue(
        CalendarProviderType::Google,
        "google-1",
        "cal-25",
        Some(CalendarSyncIssue::SyncFailed),
    );
    service.set_calendar_issue(
        CalendarProviderType::Google,
        "google-1",
        "cal-disabled",
        Some(CalendarSyncIssue::SyncFailed),
    );
    service.record_discovery_success(CalendarProviderType::Google, "google-1", &discovered_page);
    assert_eq!(
        service.sync_issue(CalendarProviderType::Google, "google-1"),
        Some(CalendarSyncIssue::SyncFailed)
    );
    service.set_calendar_issue(CalendarProviderType::Google, "google-1", "cal-25", None);
    assert_eq!(
        service.sync_issue(CalendarProviderType::Google, "google-1"),
        None
    );

    server.join().unwrap();
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn calendar_reconcile_distinguishes_total_failure_from_partial_sync() {
    let root = tempfile::tempdir().unwrap();
    let runtime = runtime(root.path()).await;
    runtime
        .submit(|services| async move {
            for sql in [
                "INSERT INTO calendars (id, tracking_id_calendar, name, enabled, provider, source, color, connection_id) VALUES ('cal-1-ok', 'track-ok', 'Primary', 1, 'outlook', 'me@example.com', '#0078d4', 'outlook-1')",
                "INSERT INTO calendars (id, tracking_id_calendar, name, enabled, provider, source, color, connection_id) VALUES ('cal-2-bad', 'track-bad', 'Shared', 1, 'outlook', 'me@example.com', '#ea4335', 'outlook-1')",
            ] {
                services
                    .executor
                    .execute(sql.into(), vec![])
                    .await
                    .map_err(super::failure)?;
            }
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let service = CalendarService::new(
        format!("http://{}", listener.local_addr().unwrap()).into(),
        Arc::new(FixtureAuth),
    );
    let server = thread::spawn(move || {
        let replies = [
            (
                "/nango/connections",
                "200 OK",
                json!({"connections":[{"integration_id":"outlook","connection_id":"outlook-1"}]}),
            ),
            (
                "/calendar/outlook/list-calendars",
                "424 Failed Dependency",
                json!({"error":{"code":"outlook_mailbox_unavailable","message":"mailbox inactive"}}),
            ),
            (
                "/calendar/outlook/list-events",
                "424 Failed Dependency",
                json!({"error":{"code":"outlook_mailbox_unavailable","message":"mailbox inactive"}}),
            ),
            (
                "/calendar/outlook/list-events",
                "424 Failed Dependency",
                json!({"error":{"code":"outlook_mailbox_unavailable","message":"mailbox inactive"}}),
            ),
            (
                "/nango/connections",
                "200 OK",
                json!({"connections":[{"integration_id":"outlook","connection_id":"outlook-1"}]}),
            ),
            (
                "/calendar/outlook/list-calendars",
                "200 OK",
                json!({"value":[
                    {"id":"track-ok","name":"Primary"},
                    {"id":"track-bad","name":"Shared"}
                ]}),
            ),
            (
                "/calendar/outlook/list-events",
                "200 OK",
                json!({"value":[]}),
            ),
            (
                "/calendar/outlook/list-events",
                "500 Internal Server Error",
                json!({"error":"shared calendar failed"}),
            ),
        ];
        for (expected_path, status, response) in replies {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let mut reader = BufReader::new(socket.try_clone().unwrap());
            let mut first = String::new();
            reader.read_line(&mut first).unwrap();
            assert!(
                first.contains(expected_path),
                "expected {expected_path}, got {first}"
            );
            let mut length = 0;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" || line.is_empty() {
                    break;
                }
                if let Some((_, value)) = line
                    .to_ascii_lowercase()
                    .strip_prefix("content-length")
                    .and_then(|line| line.split_once(':'))
                {
                    length = value.trim().parse::<usize>().unwrap();
                }
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            let body = response.to_string();
            write!(
                socket,
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        }
    });

    let callback = || desktop_runtime::deeplink::IntegrationCallback {
        integration_id: "outlook".into(),
        status: "success".into(),
        return_to: Some("calendar".into()),
        disconnected_connection_id: None,
    };
    let error = service
        .reconcile(&runtime, callback(), CancellationToken::new())
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        CalendarSyncIssue::OutlookMailboxUnavailable.message()
    );
    assert_eq!(
        service.sync_issue(CalendarProviderType::Outlook, "outlook-1"),
        Some(CalendarSyncIssue::OutlookMailboxUnavailable)
    );

    service
        .reconcile(&runtime, callback(), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(
        service.sync_issue(CalendarProviderType::Outlook, "outlook-1"),
        Some(CalendarSyncIssue::SyncFailed)
    );

    server.join().unwrap();
    runtime.shutdown().await.unwrap();
}

async fn runtime(root: &std::path::Path) -> RuntimeHandle {
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: root.join("library.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    runtime
}

/// A user who finished onboarding in the shipping app isn't sent back to it, and finishing it
/// here is recorded where a rollback reads it.
#[tokio::test]
async fn channel_onboarding_follows_shipping_store_json() {
    use crate::product::onboarding;
    use anlg_desktop_identity::store_json::StoreJson;
    let root = tempfile::tempdir().unwrap();
    let runtime = runtime(root.path()).await;
    let needed = || async {
        onboarding::needed(
            data::setting_value(&runtime, onboarding::NEEDED_KEY.into())
                .await
                .unwrap()
                .as_ref(),
        )
    };
    let fresh = Arc::new(StoreJson::at(root.path().join("fresh/store.json")));
    onboarding::import_shipping(&runtime, fresh.clone())
        .await
        .unwrap();
    assert!(needed().await, "no shipping onboarding yet");

    let shipping = Arc::new(StoreJson::at(root.path().join("store.json")));
    shipping
        .set("desktop", "OnboardingNeeded2", json!(false))
        .unwrap();
    onboarding::import_shipping(&runtime, shipping)
        .await
        .unwrap();
    assert!(!needed().await);

    onboarding::complete(&runtime, Some(fresh.clone()))
        .await
        .unwrap();
    assert_eq!(
        fresh.get("desktop", "OnboardingNeeded2").unwrap(),
        Some(json!(false))
    );
}

#[tokio::test]
async fn generated_imports_and_onboarding_use_the_shipping_note_id() {
    let root = tempfile::tempdir().unwrap();
    let runtime = runtime(root.path()).await;
    let welcome = data::complete_onboarding(&runtime).await.unwrap();
    let mut ids = vec![welcome];
    for (extension, content) in [
        ("md", "# Hello 日本語 🚀"),
        ("txt", "Hello 日本語 🚀"),
        ("srt", "1\n00:00:01,000 --> 00:00:02,500\nHello\n\n"),
        ("vtt", "WEBVTT\n\n00:00:01.000 --> 00:00:02.500\nHello\n\n"),
        (
            "json",
            r#"{"notes":"Hello","summary":"Keep summary separate"}"#,
        ),
        ("csv", "title,notes\nImported,Hello\n"),
    ] {
        ids.extend(
            data::import_meetings(
                &runtime,
                data::parse(extension, "Cross-client import", content).unwrap(),
                CancellationToken::new(),
            )
            .await
            .unwrap(),
        );
    }
    for id in ids {
        let saved = data::snapshot(&runtime, id.clone()).await.unwrap();
        let note = saved
            .documents
            .iter()
            .find(|doc| doc["kind"] == "note")
            .unwrap();
        assert_eq!(note["id"], id.0.as_ref());
        assert_eq!(note["session_id"], id.0.as_ref());
        assert_eq!(note["body_format"], "prosemirror_json");
        for summary in saved
            .documents
            .iter()
            .filter(|doc| doc["kind"] == "summary")
        {
            assert_ne!(summary["id"], id.0.as_ref());
        }
    }
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn imports_join_the_connected_library_with_their_own_dates() {
    let root = tempfile::tempdir().unwrap();
    let runtime = runtime(root.path()).await;
    runtime
        .submit(|services| async move {
            for sql in [
                "INSERT OR REPLACE INTO app_settings (id, value_json) VALUES ('cloudsync_workspace_binding', '{\"workspace_id\":\"device-workspace\"}')",
                "INSERT INTO local_library_connections (account_user_id, library_workspace_id, active) VALUES ('account', 'connected-library', 1)",
            ] {
                services.executor.execute(sql.into(), vec![]).await.map_err(super::failure)?;
            }
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    let content = json!({
        "title": "Standup", "notes": "Agenda", "start_time": "2026-01-05T10:00:00+01:00",
        "end_time": 1767607200, "transcript": [{"text": "Hello"}], "attendees": [{"name": "Ada"}],
    });
    let ids = data::import_meetings(
        &runtime,
        data::parse("json", "Standup", &content.to_string()).unwrap(),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    let imported = data::snapshot(&runtime, ids[0].clone()).await.unwrap();
    assert_eq!(imported.session["created_at"], "2026-01-05T09:00:00.000Z");
    assert_eq!(imported.session["started_at"], "2026-01-05T09:00:00.000Z");
    assert_eq!(imported.session["ended_at"], "2026-01-05T10:00:00.000Z");
    assert_eq!(imported.session["owner_user_id"], "connected-library");
    let rows = [&imported.session]
        .into_iter()
        .chain(&imported.documents)
        .chain(&imported.transcripts)
        .chain(&imported.participants)
        .collect::<Vec<_>>();
    assert_eq!(rows.len(), 4);
    for row in rows {
        assert_eq!(row["workspace_id"], "device-workspace", "{row}");
    }
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn canonical_import_preserves_existing_document_ids() {
    let root = tempfile::tempdir().unwrap();
    let runtime = runtime(root.path()).await;
    let mut meeting = data::parse("md", "Imported archive", "Exact note")
        .unwrap()
        .remove(0);
    meeting.documents[0]["id"] = json!("archived-note-id");
    meeting.documents.push(json!({
        "id": "archived-summary-id",
        "session_id": meeting.session["id"],
        "kind": "summary",
        "body_format": "prosemirror_json",
        "body": r#"{"type":"doc","content":[{"type":"paragraph"}]}"#,
    }));
    let parsed = data::parse("json", "Archive", &serde_json::to_string(&meeting).unwrap()).unwrap();
    let ids = data::import_meetings(&runtime, parsed, CancellationToken::new())
        .await
        .unwrap();
    let imported = data::snapshot(&runtime, ids[0].clone()).await.unwrap();
    for original in meeting.documents {
        let restored = imported
            .documents
            .iter()
            .find(|doc| doc["id"] == original["id"])
            .unwrap();
        assert_eq!(restored["session_id"], original["session_id"]);
        assert_eq!(restored["body"], original["body"]);
    }
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn onboarding_is_durable_and_reuses_the_welcome_session() {
    let root = tempfile::tempdir().unwrap();
    let runtime = runtime(root.path()).await;
    let first = data::complete_onboarding(&runtime).await.unwrap();
    let second = data::complete_onboarding(&runtime).await.unwrap();
    assert_eq!(first, second);
    let meeting = data::snapshot(&runtime, first.clone()).await.unwrap();
    assert!(
        meeting.documents[0]["body"]
            .as_str()
            .unwrap()
            .contains("Join &amp; record")
            || meeting.documents[0]["body"]
                .as_str()
                .unwrap()
                .contains("Join & record")
    );
    assert_eq!(
        data::setting_value(&runtime, "onboarding_needed".into())
            .await
            .unwrap(),
        Some(json!(false))
    );
    runtime.shutdown().await.unwrap();
    let reopened = self::runtime(root.path()).await;
    assert_eq!(data::complete_onboarding(&reopened).await.unwrap(), first);
    reopened.shutdown().await.unwrap();
}

#[tokio::test]
async fn imports_are_atomic_conflict_preserving_and_keep_opaque_documents() {
    let root = tempfile::tempdir().unwrap();
    let runtime = runtime(root.path()).await;
    let mut meeting = data::parse("md", "日本語 😀", "# Hello").unwrap().remove(0);
    let opaque = r#" { "type":"doc", "extra":{"keep":true}, "content":[{"type":"futureNode","attrs":{"value":"😀"}}] } "#;
    meeting.documents[0]["body"] = json!(opaque);
    let ids = data::import_meetings(&runtime, vec![meeting.clone()], CancellationToken::new())
        .await
        .unwrap();
    let restored = data::snapshot(&runtime, ids[0].clone()).await.unwrap();
    assert_eq!(restored.documents[0]["body"], opaque);
    assert!(matches!(
        data::import_meetings(&runtime, vec![meeting], CancellationToken::new()).await,
        Err(ServiceError::Conflict)
    ));
    let mut other = data::parse("md", "New", "not committed").unwrap().remove(0);
    let duplicate = other.clone();
    assert!(
        data::import_meetings(
            &runtime,
            vec![other.clone(), duplicate],
            CancellationToken::new()
        )
        .await
        .is_err()
    );
    other.session["future_column"] = json!("must not be dropped");
    assert!(
        data::import_meetings(&runtime, vec![other], CancellationToken::new())
            .await
            .is_err()
    );
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    assert!(matches!(
        data::import_files(&runtime, vec![root.path().join("missing.md")], cancelled).await,
        Err(ServiceError::Cancelled)
    ));
    assert_eq!(
        runtime
            .library(LibraryQuery::default(), CancellationToken::new())
            .unwrap()
            .receive()
            .await
            .unwrap()
            .items
            .len(),
        1
    );
    let path = root.path().join("opaque.json");
    export::export(
        &restored,
        &ExportOptions {
            format: Format::Canonical,
            ..Default::default()
        },
        &path,
    )
    .unwrap();
    let exported: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    assert_eq!(exported["documents"][0]["body"], opaque);
    assert!(
        export::content(
            &restored,
            &ExportOptions {
                memo: true,
                ..Default::default()
            }
        )
        .is_err()
    );
    runtime.shutdown().await.unwrap();
}

#[test]
fn transcript_only_imports_provide_editable_empty_memos() {
    for (extension, content) in [
        ("srt", "1\n00:00:01,000 --> 00:00:02,500\nAda: Hello\n\n"),
        ("vtt", "WEBVTT\n\n00:00:01.000 --> 00:00:02.500\nHello\n\n"),
        ("txt", "Hello"),
        ("json", r#"{"transcript":"Hello"}"#),
        ("md", ""),
    ] {
        let meeting = data::parse(extension, "Imported", content)
            .unwrap()
            .remove(0);
        let body = meeting.documents[0]["body"].as_str().unwrap();
        let document = crate::editor::document::Document::parse(body.into()).unwrap();
        let mut editor = crate::editor::model::EditorModel::new(document);
        editor.replace(editor.selection.range(), "Memo 😀").unwrap();
        let saved = editor.document.serialize_for_save().unwrap();
        assert!(saved.contains("Memo 😀"));
        crate::editor::document::Document::parse(saved).unwrap();
    }
}

#[test]
fn source_formats_preserve_unicode_speakers_timing_and_original_fields() {
    for extension in ["srt", "vtt"] {
        let text = if extension == "srt" {
            "1\n00:00:01,000 --> 00:00:02,500\nAda: こんにちは 😀\n\n"
        } else {
            "WEBVTT\n\n00:00:01.000 --> 00:00:02.500\n<v Ada>こんにちは 😀</v>\n\n"
        };
        let meeting = data::parse(extension, "Captions", text).unwrap().remove(0);
        let words: Value =
            serde_json::from_str(meeting.transcripts[0]["words_json"].as_str().unwrap()).unwrap();
        assert_eq!(words[0]["start_ms"], 1000);
        assert_eq!(words[0]["end_ms"], 2500);
        assert_eq!(words[0]["speaker"], "Ada");
        let output = export::content(
            &meeting,
            &ExportOptions {
                transcript: true,
                ..Default::default()
            },
        )
        .unwrap();
        let items = output.transcript.unwrap().items;
        assert_eq!(items[0].speaker.as_deref(), Some("Ada"));
        assert!(items[0].text.contains("こんにちは 😀"));
    }
    let meeting = data::parse(
        "csv",
        "CSV",
        "title,notes,custom\n\"日本語 😀\",\"memo, with comma\",preserve\n",
    )
    .unwrap()
    .remove(0);
    let original: Value =
        serde_json::from_str(meeting.session["metadata_json"].as_str().unwrap()).unwrap();
    assert_eq!(original["import_original"]["custom"], "preserve");
    assert_eq!(meeting.title(), "日本語 😀");
}

#[test]
fn all_shipping_export_formats_write_real_output() {
    let root = tempfile::tempdir().unwrap();
    let meeting = data::parse(
        "md",
        "Unicode 😀",
        "# Heading\n\n**Memo** and 日本語.\n\n- One\n- Two",
    )
    .unwrap()
    .remove(0);
    for format in [
        Format::Text,
        Format::Markdown,
        Format::Org,
        Format::Pdf,
        Format::Canonical,
    ] {
        let path = root.path().join(format!("export.{}", format.extension()));
        export::export(
            &meeting,
            &ExportOptions {
                format,
                memo: true,
                ..Default::default()
            },
            &path,
        )
        .unwrap();
        let bytes = fs::read(path).unwrap();
        assert!(!bytes.is_empty());
        if format == Format::Pdf {
            assert!(bytes.starts_with(b"%PDF"));
        } else {
            assert!(String::from_utf8(bytes).unwrap().contains("日本語"));
        }
    }
}

#[test]
fn storage_move_checks_containment_tampering_and_rolls_back_pointer() {
    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("source");
    let target = root.path().join("target");
    fs::create_dir_all(source.join("empty")).unwrap();
    fs::write(source.join("database"), b"sqlite fixture").unwrap();
    let cancel = CancellationToken::new();
    assert!(PreparedMove::prepare(&source, &source.join("child"), &cancel).is_err());
    let prepared = PreparedMove::prepare(&source, &target, &cancel).unwrap();
    fs::write(source.join("database"), b"changed after prepare").unwrap();
    assert!(matches!(
        prepared.commit(&root.path().join("pointer.json"), &cancel),
        Err(ServiceError::Conflict)
    ));
    prepared.abort().unwrap();
    let prepared = PreparedMove::prepare(&source, &target, &cancel).unwrap();
    let pointer = root.path().join("pointer.json");
    fs::write(&pointer, "\"old\"").unwrap();
    let committed = prepared.commit(&pointer, &cancel).unwrap();
    assert_eq!(
        fs::read(target.join("database")).unwrap(),
        b"changed after prepare"
    );
    assert!(source.join("database").exists());
    assert!(target.join("empty").is_dir());
    committed.rollback().unwrap();
    assert_eq!(fs::read_to_string(&pointer).unwrap(), "\"old\"");
    assert!(PreparedMove::prepare(&source, &target, &cancel).is_err());
    cancel.cancel();
    assert!(matches!(
        PreparedMove::prepare(&source, &root.path().join("cancelled"), &cancel),
        Err(ServiceError::Cancelled)
    ));
}

#[tokio::test]
async fn transcript_exports_name_own_mic_from_self_contact_and_fall_back_to_you_when_blank_or_cleared()
 {
    use crate::workspace::contacts::ops::{self, Kind, Write};

    let root = tempfile::tempdir().unwrap();
    let runtime = runtime(root.path()).await;
    runtime
        .submit(|services| async move {
            for sql in [
                "INSERT INTO sessions (id, title) VALUES ('s', 'Export Sync')",
                "INSERT INTO humans (id, name) VALUES ('h-me', 'Jane Doe'), ('h-blank', '   ')",
                r#"INSERT INTO transcripts (id, session_id, started_at_ms, ended_at_ms, words_json)
                   VALUES ('t', 's', 0, 1000, '[{"id":"w1","text":"My update.","start_ms":0,"end_ms":200,"channel":0},{"id":"w2","text":"Remote reply.","start_ms":300,"end_ms":500,"channel":1}]')"#,
            ] {
                services
                    .executor
                    .execute(sql.into(), vec![])
                    .await
                    .map_err(super::failure)?;
            }
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();

    let export_speakers = |format: Format, name: &str| {
        let runtime = runtime.clone();
        let path = root.path().join(name);
        async move {
            let meeting = data::snapshot(&runtime, desktop_runtime::SessionId("s".into()))
                .await
                .unwrap();
            let options = ExportOptions {
                format,
                transcript: true,
                ..Default::default()
            };
            let content = export::content(&meeting, &options).unwrap();
            export::export(&meeting, &options, &path).unwrap();
            let text = fs::read_to_string(&path).unwrap();
            let speakers = content
                .transcript
                .unwrap()
                .items
                .into_iter()
                .map(|item| item.speaker.unwrap_or_default())
                .collect::<Vec<_>>();
            (speakers, text, meeting.self_human_id)
        }
    };

    // Unset defaults to "You" for DirectMic and "Speaker 1" for remote.
    let (speakers, md, self_id) = export_speakers(Format::Markdown, "unset.md").await;
    assert_eq!(speakers, ["You", "Speaker 1"]);
    assert!(md.contains("You") && md.contains("My update."), "{md}");
    assert_eq!(self_id, None);

    // Selecting "This is me" names DirectMic in Markdown, Text, and Canonical JSON exports.
    ops::submit(&runtime, Write::SetSelfHuman(Some("h-me".into())))
        .unwrap()
        .receive()
        .await
        .unwrap();
    let (speakers, md, self_id) = export_speakers(Format::Markdown, "named.md").await;
    assert_eq!(speakers, ["Jane Doe", "Speaker 1"]);
    assert!(md.contains("Jane Doe") && md.contains("My update."), "{md}");
    assert_eq!(self_id.as_deref(), Some("h-me"));

    let (_, txt, _) = export_speakers(Format::Text, "named.txt").await;
    assert!(
        txt.contains("Jane Doe") && txt.contains("My update."),
        "{txt}"
    );

    // Blank/whitespace name falls back to "You".
    ops::submit(&runtime, Write::SetSelfHuman(Some("h-blank".into())))
        .unwrap()
        .receive()
        .await
        .unwrap();
    let (speakers, md, _) = export_speakers(Format::Markdown, "blank.md").await;
    assert_eq!(speakers, ["You", "Speaker 1"]);
    assert!(md.contains("You: My update."), "{md}");

    // Canonical JSON preserves `self_human_id` and the self contact row, and importing into a
    // destination profile with a different "This is me" contact preserves the original mic speaker
    // on both rendering and re-export without overwriting the destination's global setting.
    ops::submit(&runtime, Write::SetSelfHuman(Some("h-me".into())))
        .unwrap()
        .receive()
        .await
        .unwrap();
    let (_, canonical_json, _) = export_speakers(Format::Canonical, "named.json").await;
    let canonical: Value = serde_json::from_str(&canonical_json).unwrap();
    assert_eq!(canonical["self_human_id"], "h-me");
    assert!(
        canonical["humans"]
            .as_array()
            .unwrap()
            .iter()
            .any(|human| human["id"] == "h-me" && human["name"] == "Jane Doe")
    );

    let dest_dir = tempfile::tempdir().unwrap();
    let dest_runtime = self::runtime(dest_dir.path()).await;
    dest_runtime
        .submit(|services| async move {
            services
                .executor
                .execute(
                    "INSERT INTO humans (id, name) VALUES ('h-bob', 'Bob Smith')".into(),
                    vec![],
                )
                .await
                .map_err(super::failure)?;
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    ops::submit(&dest_runtime, Write::SetSelfHuman(Some("h-bob".into())))
        .unwrap()
        .receive()
        .await
        .unwrap();

    let imported_ids = data::import_files(
        &dest_runtime,
        vec![root.path().join("named.json")],
        CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(imported_ids, vec![desktop_runtime::SessionId("s".into())]);

    // Destination profile's global "This is me" remains Bob.
    let dest_global_self = dest_runtime
        .submit(
            |services| async move { crate::meeting::speaker::load_self_identity(&services).await },
        )
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(dest_global_self.human_id.as_deref(), Some("h-bob"));

    // Re-exporting and rendering the imported meeting preserve Jane (not Bob).
    let reexported_snap = data::snapshot(&dest_runtime, desktop_runtime::SessionId("s".into()))
        .await
        .unwrap();
    assert_eq!(reexported_snap.self_human_id.as_deref(), Some("h-me"));
    let reexported_md_path = dest_dir.path().join("reexported.md");
    export::export(
        &reexported_snap,
        &ExportOptions {
            format: Format::Markdown,
            transcript: true,
            ..Default::default()
        },
        &reexported_md_path,
    )
    .unwrap();
    let reexported_md = fs::read_to_string(&reexported_md_path).unwrap();
    assert!(
        reexported_md.contains("Jane Doe") && !reexported_md.contains("Bob Smith"),
        "{reexported_md}"
    );
    let loaded = crate::meeting::store::TranscriptStore(dest_runtime.clone())
        .load(
            desktop_runtime::SessionId("s".into()),
            CancellationToken::new(),
        )
        .unwrap()
        .receive()
        .await
        .unwrap();
    let loaded_speakers: Vec<&str> = loaded
        .segments
        .iter()
        .map(|segment| segment.speaker_label.as_str())
        .collect();
    assert_eq!(loaded_speakers, ["Jane Doe", "Speaker 1"]);
    dest_runtime.shutdown().await.unwrap();

    // Deleting the "This is me" contact clears the setting and keeps exports labeled "You".
    ops::submit(&runtime, Write::Delete(Kind::Human, "h-me".into()))
        .unwrap()
        .receive()
        .await
        .unwrap();
    let (speakers, md, self_id) = export_speakers(Format::Markdown, "deleted.md").await;
    assert_eq!(speakers, ["You", "Speaker 1"]);
    assert!(md.contains("You: My update."), "{md}");
    assert_eq!(self_id, None);

    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn resuming_listening_on_canonical_import_uses_local_self_without_overwriting_imported_mic_speaker()
 {
    use crate::meeting::store::{SpeakerAssignment, SpeakerScope, TranscriptStore};
    use crate::workspace::contacts::ops::{self, Write};

    // Source profile (Jane) exports a meeting with unassigned DirectMic words.
    let jane_dir = tempfile::tempdir().unwrap();
    let jane_runtime = runtime(jane_dir.path()).await;
    jane_runtime
        .submit(|services| async move {
            for sql in [
                "INSERT INTO sessions (id, title) VALUES ('s', 'Imported Resume')",
                "INSERT INTO humans (id, name) VALUES ('h-jane', 'Jane Doe')",
                r#"INSERT INTO transcripts (id, session_id, started_at_ms, ended_at_ms, words_json)
                   VALUES ('t-jane', 's', 0, 1000, '[{"id":"w1","text":"Jane update.","start_ms":0,"end_ms":200,"channel":0},{"id":"w2","text":"Remote question.","start_ms":300,"end_ms":500,"channel":1}]')"#,
            ] {
                services
                    .executor
                    .execute(sql.into(), vec![])
                    .await
                    .map_err(super::failure)?;
            }
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    ops::submit(&jane_runtime, Write::SetSelfHuman(Some("h-jane".into())))
        .unwrap()
        .receive()
        .await
        .unwrap();
    let jane_snap = data::snapshot(&jane_runtime, desktop_runtime::SessionId("s".into()))
        .await
        .unwrap();
    let export_path = jane_dir.path().join("jane.json");
    export::export(
        &jane_snap,
        &ExportOptions {
            format: Format::Canonical,
            transcript: true,
            ..Default::default()
        },
        &export_path,
    )
    .unwrap();
    jane_runtime.shutdown().await.unwrap();

    // Destination profile (Bob) imports Jane's export and resumes listening with a new transcript.
    let bob_dir = tempfile::tempdir().unwrap();
    let bob_runtime = runtime(bob_dir.path()).await;
    bob_runtime
        .submit(|services| async move {
            services
                .executor
                .execute(
                    "INSERT INTO humans (id, name) VALUES ('h-bob', 'Bob Smith'), ('h-charlie', 'Charlie')"
                        .into(),
                    vec![],
                )
                .await
                .map_err(super::failure)?;
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    ops::submit(&bob_runtime, Write::SetSelfHuman(Some("h-bob".into())))
        .unwrap()
        .receive()
        .await
        .unwrap();
    data::import_files(&bob_runtime, vec![export_path], CancellationToken::new())
        .await
        .unwrap();

    // Resuming listening inserts a fresh live_capture transcript without a per-transcript override.
    bob_runtime
        .submit(|services| async move {
            services
                .executor
                .execute(
                    r#"INSERT INTO transcripts (id, session_id, source, started_at_ms, ended_at_ms, words_json)
                       VALUES ('t-bob', 's', 'live_capture', 2000, 3000, '[{"id":"w3","text":"Bob follow-up.","start_ms":0,"end_ms":200,"channel":0},{"id":"w4","text":"Remote follow-up.","start_ms":300,"end_ms":500,"channel":1}]')"#
                        .into(),
                    vec![],
                )
                .await
                .map_err(super::failure)?;
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();

    let store = TranscriptStore(bob_runtime.clone());
    let loaded = store
        .load(
            desktop_runtime::SessionId("s".into()),
            CancellationToken::new(),
        )
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(loaded.self_identity.human_id.as_deref(), Some("h-bob"));
    let loaded_speakers: Vec<&str> = loaded
        .segments
        .iter()
        .map(|segment| segment.speaker_label.as_str())
        .collect();
    assert_eq!(
        loaded_speakers,
        ["Jane Doe", "Speaker 1", "Bob Smith", "Speaker 1"]
    );

    // Export renders Jane's imported turn as Jane and Bob's resumed turn as Bob.
    let bob_snap = data::snapshot(&bob_runtime, desktop_runtime::SessionId("s".into()))
        .await
        .unwrap();
    assert_eq!(bob_snap.self_human_id.as_deref(), Some("h-bob"));
    let bob_md_path = bob_dir.path().join("resumed.md");
    export::export(
        &bob_snap,
        &ExportOptions {
            format: Format::Markdown,
            transcript: true,
            ..Default::default()
        },
        &bob_md_path,
    )
    .unwrap();
    let bob_md = fs::read_to_string(&bob_md_path).unwrap();
    assert!(bob_md.contains("Jane Doe: Jane update."), "{bob_md}");
    assert!(bob_md.contains("Bob Smith: Bob follow-up."), "{bob_md}");

    // Re-exporting canonical JSON and importing into a third profile preserves both speakers.
    let bob_json_path = bob_dir.path().join("bob.json");
    export::export(
        &bob_snap,
        &ExportOptions {
            format: Format::Canonical,
            transcript: true,
            ..Default::default()
        },
        &bob_json_path,
    )
    .unwrap();
    let third_dir = tempfile::tempdir().unwrap();
    let third_runtime = runtime(third_dir.path()).await;
    data::import_files(
        &third_runtime,
        vec![bob_json_path],
        CancellationToken::new(),
    )
    .await
    .unwrap();
    let third_loaded = TranscriptStore(third_runtime.clone())
        .load(
            desktop_runtime::SessionId("s".into()),
            CancellationToken::new(),
        )
        .unwrap()
        .receive()
        .await
        .unwrap();
    let third_speakers: Vec<&str> = third_loaded
        .segments
        .iter()
        .map(|segment| segment.speaker_label.as_str())
        .collect();
    assert_eq!(
        third_speakers,
        ["Jane Doe", "Speaker 1", "Bob Smith", "Speaker 1"]
    );
    third_runtime.shutdown().await.unwrap();

    // Clearing Bob's "This is me" switches Bob's resumed mic turn to "You" while keeping Jane.
    ops::submit(&bob_runtime, Write::SetSelfHuman(None))
        .unwrap()
        .receive()
        .await
        .unwrap();
    let unnamed_loaded = store
        .load(
            desktop_runtime::SessionId("s".into()),
            CancellationToken::new(),
        )
        .unwrap()
        .receive()
        .await
        .unwrap();
    let unnamed_speakers: Vec<&str> = unnamed_loaded
        .segments
        .iter()
        .map(|segment| segment.speaker_label.as_str())
        .collect();
    assert_eq!(
        unnamed_speakers,
        ["Jane Doe", "Speaker 1", "You", "Speaker 1"]
    );

    // Apply-to-all speaker assignment on Bob's resumed turn does not overwrite Jane's imported turn.
    ops::submit(&bob_runtime, Write::SetSelfHuman(Some("h-bob".into())))
        .unwrap()
        .receive()
        .await
        .unwrap();
    store
        .assign_participants(
            desktop_runtime::SessionId("s".into()),
            vec![SpeakerAssignment {
                transcript_id: "t-bob".into(),
                anchor: "w3".into(),
                human_id: "h-charlie".into(),
                scope: SpeakerScope::AllUnnumbered {
                    key: anlg_transcript::SegmentKey {
                        channel: anlg_transcript::ChannelProfile::DirectMic,
                        speaker_index: None,
                        speaker_human_id: None,
                    },
                    speaker_label: "Bob Smith".into(),
                },
            }],
            None,
            None,
        )
        .unwrap()
        .receive()
        .await
        .unwrap();
    let reassigned = store
        .load(
            desktop_runtime::SessionId("s".into()),
            CancellationToken::new(),
        )
        .unwrap()
        .receive()
        .await
        .unwrap();
    let reassigned_speakers: Vec<&str> = reassigned
        .segments
        .iter()
        .map(|segment| segment.speaker_label.as_str())
        .collect();
    assert_eq!(
        reassigned_speakers,
        ["Jane Doe", "Speaker 1", "Charlie", "Speaker 1"]
    );

    bob_runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn merging_imported_mic_contact_preserves_attribution_in_transcript_and_export_without_speaker_context()
 {
    use crate::meeting::store::TranscriptStore;
    use crate::workspace::contacts::ops::{self, Write};

    // Export a meeting with Jane as self and no speaker_context intervals.
    let jane_dir = tempfile::tempdir().unwrap();
    let jane_runtime = runtime(jane_dir.path()).await;
    jane_runtime
        .submit(|services| async move {
            for sql in [
                "INSERT INTO sessions (id, title) VALUES ('s', 'Merge Test')",
                "INSERT INTO humans (id, name) VALUES ('h-jane', 'Jane Doe')",
                r#"INSERT INTO transcripts (id, session_id, started_at_ms, ended_at_ms, words_json)
                   VALUES ('t-jane', 's', 0, 1000, '[{"id":"w1","text":"My update.","start_ms":0,"end_ms":200,"channel":0},{"id":"w2","text":"Remote reply.","start_ms":300,"end_ms":500,"channel":1}]')"#,
            ] {
                services
                    .executor
                    .execute(sql.into(), vec![])
                    .await
                    .map_err(super::failure)?;
            }
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    ops::submit(&jane_runtime, Write::SetSelfHuman(Some("h-jane".into())))
        .unwrap()
        .receive()
        .await
        .unwrap();
    let jane_snap = data::snapshot(&jane_runtime, desktop_runtime::SessionId("s".into()))
        .await
        .unwrap();
    let export_path = jane_dir.path().join("jane.json");
    export::export(
        &jane_snap,
        &ExportOptions {
            format: Format::Canonical,
            transcript: true,
            ..Default::default()
        },
        &export_path,
    )
    .unwrap();
    jane_runtime.shutdown().await.unwrap();

    // Import into Bob's profile and merge Jane's imported contact into an existing local contact.
    let bob_dir = tempfile::tempdir().unwrap();
    let bob_runtime = runtime(bob_dir.path()).await;
    bob_runtime
        .submit(|services| async move {
            services
                .executor
                .execute(
                    "INSERT INTO humans (id, name) VALUES ('h-bob', 'Bob Smith'), ('h-jane-local', 'Jane Local')"
                        .into(),
                    vec![],
                )
                .await
                .map_err(super::failure)?;
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    ops::submit(&bob_runtime, Write::SetSelfHuman(Some("h-bob".into())))
        .unwrap()
        .receive()
        .await
        .unwrap();
    data::import_files(&bob_runtime, vec![export_path], CancellationToken::new())
        .await
        .unwrap();

    ops::submit(
        &bob_runtime,
        Write::Merge {
            selected: "h-jane-local".into(),
            duplicate: "h-jane".into(),
        },
    )
    .unwrap()
    .receive()
    .await
    .unwrap();

    let loaded = TranscriptStore(bob_runtime.clone())
        .load(
            desktop_runtime::SessionId("s".into()),
            CancellationToken::new(),
        )
        .unwrap()
        .receive()
        .await
        .unwrap();
    let loaded_speakers: Vec<&str> = loaded
        .segments
        .iter()
        .map(|segment| segment.speaker_label.as_str())
        .collect();
    assert_eq!(loaded_speakers, ["Jane Local", "Speaker 1"]);

    let merged_snap = data::snapshot(&bob_runtime, desktop_runtime::SessionId("s".into()))
        .await
        .unwrap();
    assert_eq!(merged_snap.self_human_id.as_deref(), Some("h-jane-local"));
    assert!(
        merged_snap
            .humans
            .iter()
            .any(|human| human["id"] == "h-jane-local" && human["name"] == "Jane Local")
    );
    let md_path = bob_dir.path().join("merged.md");
    export::export(
        &merged_snap,
        &ExportOptions {
            format: Format::Markdown,
            transcript: true,
            ..Default::default()
        },
        &md_path,
    )
    .unwrap();
    let md = fs::read_to_string(&md_path).unwrap();
    assert!(
        md.contains("Jane Local: My update.")
            && !md.contains("Jane Doe")
            && !md.contains("Bob Smith")
            && !md.contains("You:"),
        "{md}"
    );

    bob_runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn reimporting_resumed_unnamed_mic_keeps_it_anonymous_for_named_recipient() {
    use crate::meeting::store::TranscriptStore;
    use crate::workspace::contacts::ops::{self, Write};

    // Jane exports a meeting where her mic is attributed to Jane Doe.
    let jane_dir = tempfile::tempdir().unwrap();
    let jane_runtime = runtime(jane_dir.path()).await;
    jane_runtime
        .submit(|services| async move {
            for sql in [
                "INSERT INTO sessions (id, title) VALUES ('s', 'Re-export Test')",
                "INSERT INTO humans (id, name) VALUES ('h-jane', 'Jane Doe')",
                r#"INSERT INTO transcripts (id, session_id, started_at_ms, ended_at_ms, words_json)
                   VALUES ('t-jane', 's', 0, 1000, '[{"id":"w1","text":"Jane speaking.","start_ms":0,"end_ms":200,"channel":0}]')"#,
            ] {
                services
                    .executor
                    .execute(sql.into(), vec![])
                    .await
                    .map_err(super::failure)?;
            }
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    ops::submit(&jane_runtime, Write::SetSelfHuman(Some("h-jane".into())))
        .unwrap()
        .receive()
        .await
        .unwrap();
    let jane_snap = data::snapshot(&jane_runtime, desktop_runtime::SessionId("s".into()))
        .await
        .unwrap();
    let jane_export = jane_dir.path().join("jane.json");
    export::export(
        &jane_snap,
        &ExportOptions {
            format: Format::Canonical,
            transcript: true,
            ..Default::default()
        },
        &jane_export,
    )
    .unwrap();
    jane_runtime.shutdown().await.unwrap();

    // Bob (with no "This is me" contact configured) imports Jane's meeting, resumes recording,
    // and exports the combined session.
    let bob_dir = tempfile::tempdir().unwrap();
    let bob_runtime = runtime(bob_dir.path()).await;
    data::import_files(&bob_runtime, vec![jane_export], CancellationToken::new())
        .await
        .unwrap();
    bob_runtime
        .submit(|services| async move {
            services
                .executor
                .execute(
                    r#"INSERT INTO transcripts (id, session_id, started_at_ms, ended_at_ms, words_json)
                       VALUES ('t-bob', 's', 5000, 6000, '[{"id":"w2","text":"Unnamed follow-up.","start_ms":0,"end_ms":200,"channel":0}]')"#
                        .into(),
                    vec![],
                )
                .await
                .map_err(super::failure)?;
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    let bob_snap = data::snapshot(&bob_runtime, desktop_runtime::SessionId("s".into()))
        .await
        .unwrap();
    let bob_export = bob_dir.path().join("bob.json");
    export::export(
        &bob_snap,
        &ExportOptions {
            format: Format::Canonical,
            transcript: true,
            ..Default::default()
        },
        &bob_export,
    )
    .unwrap();
    bob_runtime.shutdown().await.unwrap();

    // Alice (with "This is me" = Alice) imports Bob's export. Bob's unnamed mic speech must stay
    // "You" instead of inheriting Alice, while a new recording resumed by Alice uses "Alice".
    let alice_dir = tempfile::tempdir().unwrap();
    let alice_runtime = runtime(alice_dir.path()).await;
    alice_runtime
        .submit(|services| async move {
            services
                .executor
                .execute(
                    "INSERT INTO humans (id, name) VALUES ('h-alice', 'Alice Chen')".into(),
                    vec![],
                )
                .await
                .map_err(super::failure)?;
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    ops::submit(&alice_runtime, Write::SetSelfHuman(Some("h-alice".into())))
        .unwrap()
        .receive()
        .await
        .unwrap();
    data::import_files(&alice_runtime, vec![bob_export], CancellationToken::new())
        .await
        .unwrap();

    let imported = TranscriptStore(alice_runtime.clone())
        .load(
            desktop_runtime::SessionId("s".into()),
            CancellationToken::new(),
        )
        .unwrap()
        .receive()
        .await
        .unwrap();
    let imported_speakers: Vec<&str> = imported
        .segments
        .iter()
        .map(|segment| segment.speaker_label.as_str())
        .collect();
    assert_eq!(imported_speakers, ["Jane Doe", "You"]);

    // Alice resumes recording and exports again; Markdown & canonical exports must keep Jane,
    // anonymous "You", and Alice distinct.
    alice_runtime
        .submit(|services| async move {
            services
                .executor
                .execute(
                    r#"INSERT INTO transcripts (id, session_id, started_at_ms, ended_at_ms, words_json)
                       VALUES ('t-alice', 's', 10000, 11000, '[{"id":"w3","text":"Alice closing.","start_ms":0,"end_ms":200,"channel":0}]')"#
                        .into(),
                    vec![],
                )
                .await
                .map_err(super::failure)?;
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();

    let alice_snap = data::snapshot(&alice_runtime, desktop_runtime::SessionId("s".into()))
        .await
        .unwrap();
    let md_path = alice_dir.path().join("alice.md");
    export::export(
        &alice_snap,
        &ExportOptions {
            format: Format::Markdown,
            transcript: true,
            ..Default::default()
        },
        &md_path,
    )
    .unwrap();
    let md = fs::read_to_string(&md_path).unwrap();
    assert!(
        md.contains("Jane Doe: Jane speaking.")
            && md.contains("You: Unnamed follow-up.")
            && md.contains("Alice Chen: Alice closing."),
        "{md}"
    );
    let alice_export = alice_dir.path().join("alice.json");
    export::export(
        &alice_snap,
        &ExportOptions {
            format: Format::Canonical,
            transcript: true,
            ..Default::default()
        },
        &alice_export,
    )
    .unwrap();
    alice_runtime.shutdown().await.unwrap();

    // Carol importing Alice's export must also preserve Jane, unnamed "You", and Alice.
    let carol_dir = tempfile::tempdir().unwrap();
    let carol_runtime = runtime(carol_dir.path()).await;
    carol_runtime
        .submit(|services| async move {
            services
                .executor
                .execute(
                    "INSERT INTO humans (id, name) VALUES ('h-carol', 'Carol Ng')".into(),
                    vec![],
                )
                .await
                .map_err(super::failure)?;
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    ops::submit(&carol_runtime, Write::SetSelfHuman(Some("h-carol".into())))
        .unwrap()
        .receive()
        .await
        .unwrap();
    data::import_files(&carol_runtime, vec![alice_export], CancellationToken::new())
        .await
        .unwrap();
    let carol_loaded = TranscriptStore(carol_runtime.clone())
        .load(
            desktop_runtime::SessionId("s".into()),
            CancellationToken::new(),
        )
        .unwrap()
        .receive()
        .await
        .unwrap();
    let carol_speakers: Vec<&str> = carol_loaded
        .segments
        .iter()
        .map(|segment| segment.speaker_label.as_str())
        .collect();
    assert_eq!(carol_speakers, ["Jane Doe", "You", "Alice Chen"]);
    carol_runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn importing_solo_meetings_after_editing_self_contact_does_not_conflict_or_overwrite() {
    use crate::meeting::store::TranscriptStore;
    use crate::workspace::contacts::ops::{self, Write};

    let jane_dir = tempfile::tempdir().unwrap();
    let jane_runtime = runtime(jane_dir.path()).await;
    jane_runtime
        .submit(|services| async move {
            for sql in [
                "INSERT INTO sessions (id, title) VALUES ('s1', 'Solo 1'), ('s2', 'Solo 2')",
                "INSERT INTO humans (id, name, updated_at) VALUES ('h-jane', 'Jane', '2026-12-01T00:00:00.000Z')",
                r#"INSERT INTO transcripts (id, session_id, started_at_ms, ended_at_ms, words_json)
                   VALUES ('t1', 's1', 0, 1000, '[{"id":"w1","text":"First solo.","start_ms":0,"end_ms":200,"channel":0}]')"#,
                r#"INSERT INTO transcripts (id, session_id, started_at_ms, ended_at_ms, words_json)
                   VALUES ('t2', 's2', 0, 1000, '[{"id":"w2","text":"Second solo.","start_ms":0,"end_ms":200,"channel":0}]')"#,
            ] {
                services
                    .executor
                    .execute(sql.into(), vec![])
                    .await
                    .map_err(super::failure)?;
            }
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    ops::submit(&jane_runtime, Write::SetSelfHuman(Some("h-jane".into())))
        .unwrap()
        .receive()
        .await
        .unwrap();
    let snap1 = data::snapshot(&jane_runtime, desktop_runtime::SessionId("s1".into()))
        .await
        .unwrap();

    // Edit Jane's contact between exports so the two snapshots carry different human rows.
    jane_runtime
        .submit(|services| async move {
            services
                .executor
                .execute(
                    "UPDATE humans SET name = 'Jane Doe', updated_at = '2026-12-02T00:00:00.000Z' WHERE id = 'h-jane'"
                        .into(),
                    vec![],
                )
                .await
                .map_err(super::failure)?;
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    let snap2 = data::snapshot(&jane_runtime, desktop_runtime::SessionId("s2".into()))
        .await
        .unwrap();
    jane_runtime.shutdown().await.unwrap();

    // Batch import into a fresh database must succeed without Conflict and keep attribution.
    let batch_dir = tempfile::tempdir().unwrap();
    let batch_runtime = runtime(batch_dir.path()).await;
    data::import_meetings(
        &batch_runtime,
        vec![snap1.clone(), snap2.clone()],
        CancellationToken::new(),
    )
    .await
    .unwrap();
    for session_id in ["s1", "s2"] {
        let loaded = TranscriptStore(batch_runtime.clone())
            .load(
                desktop_runtime::SessionId(session_id.into()),
                CancellationToken::new(),
            )
            .unwrap()
            .receive()
            .await
            .unwrap();
        assert_eq!(loaded.segments[0].speaker_label, "Jane Doe");
    }
    batch_runtime.shutdown().await.unwrap();

    // Sequential import into a database that already has a locally edited contact row must also
    // succeed without overwriting the destination contact.
    let seq_dir = tempfile::tempdir().unwrap();
    let seq_runtime = runtime(seq_dir.path()).await;
    seq_runtime
        .submit(|services| async move {
            services
                .executor
                .execute(
                    "INSERT INTO humans (id, name, email, updated_at) VALUES ('h-jane', 'Jane Local', 'local@example.com', '2026-12-03T00:00:00.000Z')"
                        .into(),
                    vec![],
                )
                .await
                .map_err(super::failure)?;
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    data::import_meetings(&seq_runtime, vec![snap1], CancellationToken::new())
        .await
        .unwrap();
    data::import_meetings(&seq_runtime, vec![snap2], CancellationToken::new())
        .await
        .unwrap();
    let rows = seq_runtime
        .submit(|services| async move {
            services
                .executor
                .execute(
                    "SELECT name, email FROM humans WHERE id = 'h-jane'".into(),
                    vec![],
                )
                .await
                .map_err(super::failure)
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(rows[0]["name"].as_str(), Some("Jane Local"));
    assert_eq!(rows[0]["email"].as_str(), Some("local@example.com"));
    for session_id in ["s1", "s2"] {
        let loaded = TranscriptStore(seq_runtime.clone())
            .load(
                desktop_runtime::SessionId(session_id.into()),
                CancellationToken::new(),
            )
            .unwrap()
            .receive()
            .await
            .unwrap();
        assert_eq!(loaded.segments[0].speaker_label, "Jane Local");
    }
    seq_runtime.shutdown().await.unwrap();
}
