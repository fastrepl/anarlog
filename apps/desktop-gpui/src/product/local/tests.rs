use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    sync::{Arc, Mutex},
    thread,
    time::Duration,
};

use anlg_calendar::CalendarProviderType;
use desktop_runtime::{CancellationToken, LibraryQuery, Profile, RuntimeHandle, ServiceError};
use futures::future::BoxFuture;
use serde_json::{Value, json};

use super::{
    calendar::{
        AccessToken, CalendarAuth, CalendarService, CalendarSyncIssue, ServerConnection,
        ServerConnections,
    },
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
        Box::pin(async {
            Ok(AccessToken::with_account(
                "fixture-token".into(),
                "fixture-account",
            ))
        })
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

#[derive(Clone)]
struct SwitchableAuth {
    account_id: Arc<Mutex<Option<String>>>,
}

impl SwitchableAuth {
    fn new(account_id: Option<&str>) -> Self {
        Self {
            account_id: Arc::new(Mutex::new(account_id.map(str::to_owned))),
        }
    }

    fn set_account(&self, account_id: Option<&str>) {
        *self.account_id.lock().unwrap() = account_id.map(str::to_owned);
    }
}

impl CalendarAuth for SwitchableAuth {
    fn token(
        &self,
        _: CancellationToken,
    ) -> BoxFuture<'static, desktop_runtime::Result<AccessToken>> {
        let account_id = self.account_id.lock().unwrap().clone();
        Box::pin(async move {
            Ok(match account_id {
                Some(account_id) => AccessToken::with_account("fixture-token".into(), account_id),
                None => AccessToken::new("fixture-token".into()),
            })
        })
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

fn spawn_json_server(replies: Vec<(&'static str, Value)>) -> (Arc<str>, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let api_base: Arc<str> = format!("http://{}", listener.local_addr().unwrap()).into();
    let handle = thread::spawn(move || {
        for (expected_path, response) in replies {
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
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        }
    });
    (api_base, handle)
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
        state: None,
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

#[tokio::test]
async fn calendar_reconcile_retires_replaced_connection_events_and_preserves_verified_mailbox_selection()
 {
    let root = tempfile::tempdir().unwrap();
    let runtime = runtime(root.path()).await;
    let now = chrono::Utc::now();
    let start_iso = (now + chrono::Duration::hours(1)).to_rfc3339();
    let end_iso = (now + chrono::Duration::hours(2)).to_rfc3339();
    runtime
        .submit({
            let start_iso = start_iso.clone();
            let end_iso = end_iso.clone();
            move |services| async move {
                for (sql, params) in [
                    (
                        "INSERT INTO calendars (id, tracking_id_calendar, name, enabled, provider, source, color, connection_id) VALUES ('cal-old-primary', 'track-alice-primary', 'Calendar', 1, 'outlook', 'Alice Work', '#0078d4', 'outlook-old')",
                        vec![],
                    ),
                    (
                        "INSERT INTO calendars (id, tracking_id_calendar, name, enabled, provider, source, color, connection_id) VALUES ('cal-old-team', 'track-alice-team', 'Team', 0, 'outlook', 'Alice Work', '#0078d4', 'outlook-old')",
                        vec![],
                    ),
                    (
                        "INSERT INTO events (id, tracking_id_event, calendar_id, title, started_at, ended_at, provider) VALUES ('evt-stale', 'track-stale', 'cal-old-primary', 'Stale 10am Meeting', ?, ?, 'outlook')",
                        vec![json!(start_iso), json!(end_iso)],
                    ),
                    (
                        "INSERT INTO calendars (id, tracking_id_calendar, name, enabled, provider, source, color, connection_id) VALUES ('cal-other-primary', 'track-other-primary', 'Calendar', 1, 'outlook', 'Other Account', '#107c10', 'outlook-other')",
                        vec![],
                    ),
                    (
                        "INSERT INTO events (id, tracking_id_event, calendar_id, title, started_at, ended_at, provider) VALUES ('evt-other', 'track-other-evt', 'cal-other-primary', 'Keep Other Meeting', ?, ?, 'outlook')",
                        vec![json!(start_iso), json!(end_iso)],
                    ),
                ] {
                    services
                        .executor
                        .execute(sql.into(), params)
                        .await
                        .map_err(super::failure)?;
                }
                Ok(())
            }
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
    service
        .record_connection_owners(
            &runtime,
            &ServerConnections {
                account_id: Some("fixture-account".into()),
                connections: vec![
                    ServerConnection {
                        provider: CalendarProviderType::Outlook,
                        connection_id: "outlook-old".into(),
                        account_identity: Some("alice@work.com".into()),
                    },
                    ServerConnection {
                        provider: CalendarProviderType::Outlook,
                        connection_id: "outlook-other".into(),
                        account_identity: Some("other@work.com".into()),
                    },
                ],
            },
        )
        .await
        .unwrap();
    service.set_sync_issue(
        CalendarProviderType::Outlook,
        "outlook-old",
        Some(CalendarSyncIssue::ReconnectRequired),
    );

    let server_start = start_iso.clone();
    let server_end = end_iso.clone();
    let server = thread::spawn(move || {
        let replies = [
            // Pass 1: `outlook-old` replaced by `outlook-new` (same mailbox), `outlook-other` kept.
            (
                "/nango/connections",
                json!({"connections":[
                    {"integration_id":"outlook","connection_id":"outlook-new","account_identity":"alice@work.com"},
                    {"integration_id":"outlook","connection_id":"outlook-other","account_identity":"other@work.com"}
                ]}),
            ),
            (
                "/calendar/outlook/list-calendars",
                json!({"value":[
                    {"id":"track-alice-primary","name":"Calendar","isDefaultCalendar":true,"owner":{"name":"Alice Work","address":"alice@work.com"}},
                    {"id":"track-alice-team","name":"Team","isDefaultCalendar":false,"owner":{"name":"Alice Work","address":"alice@work.com"}}
                ]}),
            ),
            (
                "/calendar/outlook/list-events",
                json!({"value":[
                    {"id":"track-fresh","subject":"Moved 11am Meeting","start":{"dateTime":server_start,"timeZone":"UTC"},"end":{"dateTime":server_end,"timeZone":"UTC"}}
                ]}),
            ),
            (
                "/calendar/outlook/list-calendars",
                json!({"value":[
                    {"id":"track-other-primary","name":"Calendar","isDefaultCalendar":true,"owner":{"name":"Other Account","address":"other@work.com"}}
                ]}),
            ),
            (
                "/calendar/outlook/list-events",
                json!({"value":[
                    {"id":"track-other-evt","subject":"Keep Other Meeting","start":{"dateTime":server_start,"timeZone":"UTC"},"end":{"dateTime":server_end,"timeZone":"UTC"}}
                ]}),
            ),
            // Pass 2: `outlook-new` retired and replaced by a different mailbox `outlook-carol`
            // (which even has Alice's calendar shared as non-default); selections must not copy.
            (
                "/nango/connections",
                json!({"connections":[
                    {"integration_id":"outlook","connection_id":"outlook-carol","account_identity":"carol@work.com"},
                    {"integration_id":"outlook","connection_id":"outlook-other","account_identity":"other@work.com"}
                ]}),
            ),
            (
                "/calendar/outlook/list-calendars",
                json!({"value":[
                    {"id":"track-carol-primary","name":"Calendar","isDefaultCalendar":true,"owner":{"name":"Carol","address":"carol@work.com"}},
                    {"id":"track-alice-primary","name":"Alice Shared","isDefaultCalendar":false,"owner":{"name":"Alice Work","address":"alice@work.com"}}
                ]}),
            ),
            (
                "/calendar/outlook/list-calendars",
                json!({"value":[
                    {"id":"track-other-primary","name":"Calendar","isDefaultCalendar":true,"owner":{"name":"Other Account","address":"other@work.com"}}
                ]}),
            ),
            (
                "/calendar/outlook/list-events",
                json!({"value":[
                    {"id":"track-other-evt","subject":"Keep Other Meeting","start":{"dateTime":server_start,"timeZone":"UTC"},"end":{"dateTime":server_end,"timeZone":"UTC"}}
                ]}),
            ),
        ];
        for (expected_path, response) in replies {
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
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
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
        state: None,
    };

    // Pass 1: same-mailbox replacement retires `outlook-old`, preserves enabled calendars on
    // `outlook-new`, syncs fresh events, and keeps `outlook-other` untouched.
    service
        .mark_reconnect_replacement(
            &runtime,
            CalendarProviderType::Outlook,
            "fixture-account",
            "outlook-old",
        )
        .await
        .unwrap();
    service
        .reconcile(&runtime, callback(), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(
        service.sync_issue(CalendarProviderType::Outlook, "outlook-old"),
        None
    );

    let live_events = |rt: &RuntimeHandle| {
        let rt = rt.clone();
        async move {
            let rows = rt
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
    let live_calendars = |rt: &RuntimeHandle| {
        let rt = rt.clone();
        async move {
            let rows = rt
                .submit(|services| async move {
                    services
                        .executor
                        .execute(
                            "SELECT connection_id, tracking_id_calendar, enabled FROM calendars WHERE deleted_at IS NULL ORDER BY connection_id, tracking_id_calendar".into(),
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
                .map(|row| {
                    (
                        row["connection_id"].as_str().unwrap().to_owned(),
                        row["tracking_id_calendar"].as_str().unwrap().to_owned(),
                        row["enabled"].as_i64().unwrap() == 1,
                    )
                })
                .collect::<Vec<_>>()
        }
    };

    assert_eq!(
        live_calendars(&runtime).await,
        vec![
            ("outlook-new".into(), "track-alice-primary".into(), true),
            ("outlook-new".into(), "track-alice-team".into(), false),
            ("outlook-other".into(), "track-other-primary".into(), true),
        ]
    );
    assert_eq!(
        live_events(&runtime).await,
        vec!["Keep Other Meeting", "Moved 11am Meeting"]
    );

    // Pass 2: different-mailbox replacement retires `outlook-new` without copying its selections.
    service
        .mark_reconnect_replacement(
            &runtime,
            CalendarProviderType::Outlook,
            "fixture-account",
            "outlook-new",
        )
        .await
        .unwrap();
    service
        .reconcile(&runtime, callback(), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(
        live_calendars(&runtime).await,
        vec![
            ("outlook-carol".into(), "track-alice-primary".into(), false),
            ("outlook-carol".into(), "track-carol-primary".into(), false),
            ("outlook-other".into(), "track-other-primary".into(), true),
        ]
    );
    assert_eq!(live_events(&runtime).await, vec!["Keep Other Meeting"]);

    server.join().unwrap();
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn calendar_retire_missing_connections_preserves_other_accounts_and_legacy_rows_on_account_switch()
 {
    let root = tempfile::tempdir().unwrap();
    let runtime = runtime(root.path()).await;
    let now = chrono::Utc::now();
    let start_iso = (now + chrono::Duration::hours(1)).to_rfc3339();
    let end_iso = (now + chrono::Duration::hours(2)).to_rfc3339();
    runtime
        .submit({
            let start_iso = start_iso.clone();
            let end_iso = end_iso.clone();
            move |services| async move {
                for (sql, params) in [
                    (
                        "INSERT INTO calendars (id, tracking_id_calendar, name, enabled, provider, source, color, connection_id) VALUES ('cal-alice', 'track-alice', 'Alice Calendar', 1, 'outlook', 'Alice', '#0078d4', 'outlook-alice')",
                        vec![],
                    ),
                    (
                        "INSERT INTO events (id, tracking_id_event, calendar_id, title, started_at, ended_at, provider) VALUES ('evt-alice', 'track-evt-alice', 'cal-alice', 'Alice Standup', ?, ?, 'outlook')",
                        vec![json!(start_iso), json!(end_iso)],
                    ),
                    (
                        "INSERT INTO calendars (id, tracking_id_calendar, name, enabled, provider, source, color, connection_id) VALUES ('cal-legacy', 'track-legacy', 'Legacy Calendar', 1, 'outlook', 'Legacy', '#107c10', 'outlook-legacy')",
                        vec![],
                    ),
                    (
                        "INSERT INTO events (id, tracking_id_event, calendar_id, title, started_at, ended_at, provider) VALUES ('evt-legacy', 'track-evt-legacy', 'cal-legacy', 'Legacy Standup', ?, ?, 'outlook')",
                        vec![json!(start_iso), json!(end_iso)],
                    ),
                    (
                        "INSERT INTO calendars (id, tracking_id_calendar, name, enabled, provider, source, color, connection_id) VALUES ('cal-bob', 'track-bob', 'Bob Calendar', 1, 'outlook', 'Bob', '#d83b01', 'outlook-bob-stale')",
                        vec![],
                    ),
                    (
                        "INSERT INTO events (id, tracking_id_event, calendar_id, title, started_at, ended_at, provider) VALUES ('evt-bob', 'track-evt-bob', 'cal-bob', 'Bob Stale', ?, ?, 'outlook')",
                        vec![json!(start_iso), json!(end_iso)],
                    ),
                ] {
                    services
                        .executor
                        .execute(sql.into(), params)
                        .await
                        .map_err(super::failure)?;
                }
                Ok(())
            }
        })
        .unwrap()
        .receive()
        .await
        .unwrap();

    let (api_base, server) = spawn_json_server(vec![
        // Account B has no integrations.
        ("/nango/connections", json!({"connections":[]})),
        // Account A later sees `outlook-legacy` active (associating ownership)...
        (
            "/nango/connections",
            json!({"connections":[
                {"integration_id":"outlook","connection_id":"outlook-alice","account_identity":"alice@work.com"},
                {"integration_id":"outlook","connection_id":"outlook-legacy","account_identity":"legacy@work.com"}
            ]}),
        ),
        // ...and then Account A removes `outlook-legacy`.
        (
            "/nango/connections",
            json!({"connections":[
                {"integration_id":"outlook","connection_id":"outlook-alice","account_identity":"alice@work.com"}
            ]}),
        ),
    ]);

    let auth = Arc::new(SwitchableAuth::new(Some("account-alice")));
    let service = CalendarService::new(api_base, auth.clone());
    service
        .record_connection_owners(
            &runtime,
            &ServerConnections {
                account_id: Some("account-alice".into()),
                connections: vec![ServerConnection {
                    provider: CalendarProviderType::Outlook,
                    connection_id: "outlook-alice".into(),
                    account_identity: Some("alice@work.com".into()),
                }],
            },
        )
        .await
        .unwrap();
    service
        .record_connection_owners(
            &runtime,
            &ServerConnections {
                account_id: Some("account-bob".into()),
                connections: vec![ServerConnection {
                    provider: CalendarProviderType::Outlook,
                    connection_id: "outlook-bob-stale".into(),
                    account_identity: Some("bob@work.com".into()),
                }],
            },
        )
        .await
        .unwrap();

    // Switch to account-bob with an empty connection list: Alice's calendars and the unowned
    // legacy calendar stay untouched while Bob's own stale connection is retired.
    auth.set_account(Some("account-bob"));
    let bob_snapshot = service
        .server_connections(CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(bob_snapshot.account_id.as_deref(), Some("account-bob"));
    service
        .retire_missing_connections(&runtime, CalendarProviderType::Outlook, &bob_snapshot)
        .await
        .unwrap();

    let live_ids = |rt: &RuntimeHandle| {
        let rt = rt.clone();
        async move {
            let calendars = rt
                .submit(|services| async move {
                    services
                        .executor
                        .execute(
                            "SELECT id FROM calendars WHERE deleted_at IS NULL AND enabled = 1 ORDER BY id".into(),
                            vec![],
                        )
                        .await
                        .map_err(super::failure)
                })
                .unwrap()
                .receive()
                .await
                .unwrap();
            let events = rt
                .submit(|services| async move {
                    services
                        .executor
                        .execute(
                            "SELECT id FROM events WHERE deleted_at IS NULL ORDER BY id".into(),
                            vec![],
                        )
                        .await
                        .map_err(super::failure)
                })
                .unwrap()
                .receive()
                .await
                .unwrap();
            (
                calendars
                    .into_iter()
                    .map(|row| row["id"].as_str().unwrap().to_owned())
                    .collect::<Vec<_>>(),
                events
                    .into_iter()
                    .map(|row| row["id"].as_str().unwrap().to_owned())
                    .collect::<Vec<_>>(),
            )
        }
    };

    assert_eq!(
        live_ids(&runtime).await,
        (
            vec!["cal-alice".into(), "cal-legacy".into()],
            vec!["evt-alice".into(), "evt-legacy".into()],
        )
    );

    // Switch back to account-alice: once `outlook-legacy` is observed under Alice, a later
    // removal from Alice's account cleanly retires it while keeping `outlook-alice`.
    auth.set_account(Some("account-alice"));
    let alice_with_legacy = service
        .server_connections(CancellationToken::new())
        .await
        .unwrap();
    service
        .retire_missing_connections(&runtime, CalendarProviderType::Outlook, &alice_with_legacy)
        .await
        .unwrap();
    assert_eq!(
        live_ids(&runtime).await,
        (
            vec!["cal-alice".into(), "cal-legacy".into()],
            vec!["evt-alice".into(), "evt-legacy".into()],
        )
    );

    let alice_without_legacy = service
        .server_connections(CancellationToken::new())
        .await
        .unwrap();
    service
        .retire_missing_connections(
            &runtime,
            CalendarProviderType::Outlook,
            &alice_without_legacy,
        )
        .await
        .unwrap();
    assert_eq!(
        live_ids(&runtime).await,
        (vec!["cal-alice".into()], vec!["evt-alice".into()])
    );

    server.join().unwrap();
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn calendar_reconnect_recovers_persisted_selections_after_restart_and_clears_on_explicit_disconnect()
 {
    let root = tempfile::tempdir().unwrap();
    let runtime = runtime(root.path()).await;
    let now = chrono::Utc::now();
    let start_iso = (now + chrono::Duration::hours(1)).to_rfc3339();
    let end_iso = (now + chrono::Duration::hours(2)).to_rfc3339();
    runtime
        .submit({
            let start_iso = start_iso.clone();
            let end_iso = end_iso.clone();
            move |services| async move {
                for (sql, params) in [
                    (
                        "INSERT INTO calendars (id, tracking_id_calendar, name, enabled, provider, source, color, connection_id) VALUES ('cal-old-primary', 'track-alice-primary', 'Calendar', 1, 'outlook', 'Alice Work', '#0078d4', 'outlook-old')",
                        vec![],
                    ),
                    (
                        "INSERT INTO calendars (id, tracking_id_calendar, name, enabled, provider, source, color, connection_id) VALUES ('cal-old-team', 'track-alice-team', 'Team', 0, 'outlook', 'Alice Work', '#0078d4', 'outlook-old')",
                        vec![],
                    ),
                    (
                        "INSERT INTO events (id, tracking_id_event, calendar_id, title, started_at, ended_at, provider) VALUES ('evt-old', 'track-old-evt', 'cal-old-primary', 'Old Meeting', ?, ?, 'outlook')",
                        vec![json!(start_iso), json!(end_iso)],
                    ),
                ] {
                    services
                        .executor
                        .execute(sql.into(), params)
                        .await
                        .map_err(super::failure)?;
                }
                Ok(())
            }
        })
        .unwrap()
        .receive()
        .await
        .unwrap();

    let (api_base, server) = spawn_json_server(vec![
        // Pass 1 (before restart): stale `outlook-old` disappears during browser sign-in.
        ("/nango/connections", json!({"connections":[]})),
        // Pass 2 (after restart): replacement `outlook-new` appears for the same mailbox.
        (
            "/nango/connections",
            json!({"connections":[
                {"integration_id":"outlook","connection_id":"outlook-new","account_identity":"alice@work.com"}
            ]}),
        ),
        (
            "/calendar/outlook/list-calendars",
            json!({"value":[
                {"id":"track-alice-primary","name":"Calendar","isDefaultCalendar":true,"owner":{"name":"Alice Work","address":"alice@work.com"}},
                {"id":"track-alice-team","name":"Team","isDefaultCalendar":false,"owner":{"name":"Alice Work","address":"alice@work.com"}}
            ]}),
        ),
        (
            "/calendar/outlook/list-events",
            json!({"value":[
                {"id":"track-after-restart","subject":"After Restart Meeting","start":{"dateTime":start_iso,"timeZone":"UTC"},"end":{"dateTime":end_iso,"timeZone":"UTC"}}
            ]}),
        ),
        // Pass 3: background sync retires `outlook-new` before explicit disconnect clears it,
        // then a later fresh connect starts disabled.
        ("/nango/connections", json!({"connections":[]})),
        (
            "/nango/connections",
            json!({"connections":[
                {"integration_id":"outlook","connection_id":"outlook-fresh","account_identity":"alice@work.com"}
            ]}),
        ),
        (
            "/calendar/outlook/list-calendars",
            json!({"value":[
                {"id":"track-alice-primary","name":"Calendar","isDefaultCalendar":true,"owner":{"name":"Alice Work","address":"alice@work.com"}}
            ]}),
        ),
    ]);

    let service_before_restart = CalendarService::new(api_base.clone(), Arc::new(FixtureAuth));
    service_before_restart
        .record_connection_owners(
            &runtime,
            &ServerConnections {
                account_id: Some("fixture-account".into()),
                connections: vec![ServerConnection {
                    provider: CalendarProviderType::Outlook,
                    connection_id: "outlook-old".into(),
                    account_identity: Some("alice@work.com".into()),
                }],
            },
        )
        .await
        .unwrap();

    // Pass 1: desktop reconnect fallback marks `outlook-old`, then periodic sync retires it
    // while the user is still authorizing in the browser.
    service_before_restart
        .mark_reconnect_replacement(
            &runtime,
            CalendarProviderType::Outlook,
            "fixture-account",
            "outlook-old",
        )
        .await
        .unwrap();
    let missing_snapshot = service_before_restart
        .server_connections(CancellationToken::new())
        .await
        .unwrap();
    service_before_restart
        .retire_missing_connections(&runtime, CalendarProviderType::Outlook, &missing_snapshot)
        .await
        .unwrap();
    drop(service_before_restart);

    let retired_setting_count = |rt: &RuntimeHandle| {
        let rt = rt.clone();
        async move {
            let rows = rt
                .submit(|services| async move {
                    services
                        .executor
                        .execute(
                            "SELECT id FROM app_settings WHERE substr(id, 1, length('calendar_retired_connection:')) = 'calendar_retired_connection:'".into(),
                            vec![],
                        )
                        .await
                        .map_err(super::failure)
                })
                .unwrap()
                .receive()
                .await
                .unwrap();
            rows.len()
        }
    };
    assert_eq!(retired_setting_count(&runtime).await, 1);

    // Reconstruct the service (simulating an app quit/restart before browser auth finishes).
    let service_after_restart = CalendarService::new(api_base.clone(), Arc::new(FixtureAuth));
    let callback = || desktop_runtime::deeplink::IntegrationCallback {
        integration_id: "outlook".into(),
        status: "success".into(),
        return_to: Some("calendar".into()),
        disconnected_connection_id: None,
        state: None,
    };
    service_after_restart
        .reconcile(&runtime, callback(), CancellationToken::new())
        .await
        .unwrap();

    let live_calendars = |rt: &RuntimeHandle| {
        let rt = rt.clone();
        async move {
            let rows = rt
                .submit(|services| async move {
                    services
                        .executor
                        .execute(
                            "SELECT id, connection_id, tracking_id_calendar, enabled FROM calendars WHERE deleted_at IS NULL ORDER BY tracking_id_calendar".into(),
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
                .map(|row| {
                    (
                        row["id"].as_str().unwrap().to_owned(),
                        row["connection_id"].as_str().unwrap().to_owned(),
                        row["tracking_id_calendar"].as_str().unwrap().to_owned(),
                        row["enabled"].as_i64().unwrap() == 1,
                    )
                })
                .collect::<Vec<_>>()
        }
    };

    assert_eq!(
        live_calendars(&runtime).await,
        vec![
            (
                "cal-old-primary".into(),
                "outlook-new".into(),
                "track-alice-primary".into(),
                true,
            ),
            (
                "cal-old-team".into(),
                "outlook-new".into(),
                "track-alice-team".into(),
                false,
            ),
        ]
    );
    // Persisted recovery snapshot is consumed once the verified replacement commits.
    assert_eq!(retired_setting_count(&runtime).await, 0);

    // Pass 3: retirement followed by an explicit disconnect clears the persisted snapshot so a
    // subsequent fresh connection starts disabled.
    service_after_restart
        .mark_reconnect_replacement(
            &runtime,
            CalendarProviderType::Outlook,
            "fixture-account",
            "outlook-new",
        )
        .await
        .unwrap();
    let gap_snapshot = service_after_restart
        .server_connections(CancellationToken::new())
        .await
        .unwrap();
    service_after_restart
        .retire_missing_connections(&runtime, CalendarProviderType::Outlook, &gap_snapshot)
        .await
        .unwrap();
    assert_eq!(retired_setting_count(&runtime).await, 1);

    service_after_restart
        .reconcile(
            &runtime,
            desktop_runtime::deeplink::IntegrationCallback {
                integration_id: "outlook".into(),
                status: "success".into(),
                return_to: Some("calendar".into()),
                disconnected_connection_id: Some("outlook-new".into()),
                state: None,
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(retired_setting_count(&runtime).await, 0);

    let fresh_service = CalendarService::new(api_base, Arc::new(FixtureAuth));
    fresh_service
        .reconcile(&runtime, callback(), CancellationToken::new())
        .await
        .unwrap();
    let fresh_calendars = live_calendars(&runtime).await;
    assert_eq!(fresh_calendars.len(), 1);
    assert_eq!(fresh_calendars[0].1, "outlook-fresh");
    assert_eq!(fresh_calendars[0].2, "track-alice-primary");
    assert!(!fresh_calendars[0].3);

    server.join().unwrap();
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn calendar_filed_meeting_note_stays_linked_and_unfilable_after_same_mailbox_reconnect() {
    let root = tempfile::tempdir().unwrap();
    let runtime = runtime(root.path()).await;
    let now = chrono::Utc::now();
    let start_dt = now + chrono::Duration::hours(2);
    let end_dt = now + chrono::Duration::hours(3);
    let start_iso = start_dt.to_rfc3339();
    let end_iso = end_dt.to_rfc3339();
    let day = start_dt.date_naive();
    runtime
        .submit({
            let start_iso = start_iso.clone();
            let end_iso = end_iso.clone();
            move |services| async move {
                for (sql, params) in [
                    ("INSERT INTO folders (id, path) VALUES ('folder-sales', 'Sales')", vec![]),
                    (
                        "INSERT INTO calendars (id, tracking_id_calendar, name, enabled, provider, source, color, connection_id) VALUES ('cal-old-primary', 'track-alice-primary', 'Calendar', 1, 'outlook', 'Alice Work', '#0078d4', 'outlook-old')",
                        vec![],
                    ),
                    (
                        "INSERT INTO events (id, tracking_id_event, calendar_id, title, started_at, ended_at, provider) VALUES ('evt-sales', 'track-sales-evt', 'cal-old-primary', 'Sales Sync', ?, ?, 'outlook')",
                        vec![json!(start_iso), json!(end_iso)],
                    ),
                ] {
                    services
                        .executor
                        .execute(sql.into(), params)
                        .await
                        .map_err(super::failure)?;
                }
                Ok(())
            }
        })
        .unwrap()
        .receive()
        .await
        .unwrap();

    // Open the meeting note and file it under "Sales".
    let session_id = crate::workspace::calendar::open_event(&runtime, "evt-sales".into(), None)
        .unwrap()
        .receive()
        .await
        .unwrap();
    crate::workspace::folder_picker::move_notes(
        &runtime,
        vec![session_id.clone()].into(),
        "Sales".into(),
        false,
    )
    .await
    .unwrap();

    let (api_base, server) = spawn_json_server(vec![
        (
            "/nango/connections",
            json!({"connections":[
                {"integration_id":"outlook","connection_id":"outlook-new","account_identity":"alice@work.com"}
            ]}),
        ),
        (
            "/calendar/outlook/list-calendars",
            json!({"value":[
                {"id":"track-alice-primary","name":"Calendar","isDefaultCalendar":true,"owner":{"name":"Alice Work","address":"alice@work.com"}}
            ]}),
        ),
        (
            "/calendar/outlook/list-events",
            json!({"value":[
                {"id":"track-sales-evt","subject":"Sales Sync","start":{"dateTime":start_iso,"timeZone":"UTC"},"end":{"dateTime":end_iso,"timeZone":"UTC"}}
            ]}),
        ),
    ]);

    let service = CalendarService::new(api_base, Arc::new(FixtureAuth));
    service
        .record_connection_owners(
            &runtime,
            &ServerConnections {
                account_id: Some("fixture-account".into()),
                connections: vec![ServerConnection {
                    provider: CalendarProviderType::Outlook,
                    connection_id: "outlook-old".into(),
                    account_identity: Some("alice@work.com".into()),
                }],
            },
        )
        .await
        .unwrap();
    service
        .mark_reconnect_replacement(
            &runtime,
            CalendarProviderType::Outlook,
            "fixture-account",
            "outlook-old",
        )
        .await
        .unwrap();
    service
        .reconcile(
            &runtime,
            desktop_runtime::deeplink::IntegrationCallback {
                integration_id: "outlook".into(),
                status: "success".into(),
                return_to: Some("calendar".into()),
                disconnected_connection_id: None,
                state: None,
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();

    // Reconnect reused the local calendar and event IDs, so the calendar item stays linked to
    // the filed note and can be unfiled cleanly.
    let page =
        crate::workspace::calendar::load_calendar(&runtime, day, day, CancellationToken::new())
            .unwrap()
            .receive()
            .await
            .unwrap();
    let event_item = page
        .items
        .iter()
        .find(|item| !item.note && &*item.tracking == "track-sales-evt")
        .expect("reconnected meeting item");
    assert_eq!(&*event_item.id, "evt-sales");
    assert_eq!(event_item.session.as_ref(), Some(&session_id));
    assert_eq!(&*event_item.folder, "Sales");

    // Unfiling the note via its calendar item's linked session succeeds.
    crate::workspace::folder_picker::move_notes(
        &runtime,
        vec![event_item.session.clone().unwrap()].into(),
        "".into(),
        false,
    )
    .await
    .unwrap();
    let after_unfile =
        crate::workspace::calendar::load_calendar(&runtime, day, day, CancellationToken::new())
            .unwrap()
            .receive()
            .await
            .unwrap();
    let unfiled_item = after_unfile
        .items
        .iter()
        .find(|item| !item.note && &*item.tracking == "track-sales-evt")
        .expect("unfiled meeting item");
    assert_eq!(unfiled_item.session.as_ref(), Some(&session_id));
    assert_eq!(&*unfiled_item.folder, "");

    server.join().unwrap();
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn calendar_web_portal_disconnect_does_not_restore_selections_after_restart_and_fresh_connect()
 {
    let root = tempfile::tempdir().unwrap();
    let runtime = runtime(root.path()).await;
    let now = chrono::Utc::now();
    let start_iso = (now + chrono::Duration::hours(1)).to_rfc3339();
    let end_iso = (now + chrono::Duration::hours(2)).to_rfc3339();
    runtime
        .submit({
            let start_iso = start_iso.clone();
            let end_iso = end_iso.clone();
            move |services| async move {
                for (sql, params) in [
                    (
                        "INSERT INTO calendars (id, tracking_id_calendar, name, enabled, provider, source, color, connection_id) VALUES ('cal-work', 'track-alice-work', 'Work', 1, 'outlook', 'Alice Work', '#0078d4', 'outlook-portal')",
                        vec![],
                    ),
                    (
                        "INSERT INTO events (id, tracking_id_event, calendar_id, title, started_at, ended_at, provider) VALUES ('evt-work', 'track-work-evt', 'cal-work', 'Work Sync', ?, ?, 'outlook')",
                        vec![json!(start_iso), json!(end_iso)],
                    ),
                ] {
                    services
                        .executor
                        .execute(sql.into(), params)
                        .await
                        .map_err(super::failure)?;
                }
                Ok(())
            }
        })
        .unwrap()
        .receive()
        .await
        .unwrap();

    let (api_base, server) = spawn_json_server(vec![
        // Periodic sync observes removal after web-portal disconnect (no desktop callback).
        ("/nango/connections", json!({"connections":[]})),
        // After desktop restart, user connects the same mailbox freshly.
        (
            "/nango/connections",
            json!({"connections":[
                {"integration_id":"outlook","connection_id":"outlook-fresh","account_identity":"alice@work.com"}
            ]}),
        ),
        (
            "/calendar/outlook/list-calendars",
            json!({"value":[
                {"id":"track-alice-work","name":"Work","isDefaultCalendar":true,"owner":{"name":"Alice Work","address":"alice@work.com"}}
            ]}),
        ),
    ]);

    let service_before_restart = CalendarService::new(api_base.clone(), Arc::new(FixtureAuth));
    service_before_restart
        .record_connection_owners(
            &runtime,
            &ServerConnections {
                account_id: Some("fixture-account".into()),
                connections: vec![ServerConnection {
                    provider: CalendarProviderType::Outlook,
                    connection_id: "outlook-portal".into(),
                    account_identity: Some("alice@work.com".into()),
                }],
            },
        )
        .await
        .unwrap();

    let after_web_disconnect = service_before_restart
        .server_connections(CancellationToken::new())
        .await
        .unwrap();
    service_before_restart
        .retire_missing_connections(
            &runtime,
            CalendarProviderType::Outlook,
            &after_web_disconnect,
        )
        .await
        .unwrap();
    drop(service_before_restart);

    // Web-portal disconnect must retire rows without saving a transferable selection snapshot.
    let retired_rows = runtime
        .submit(|services| async move {
            services
                .executor
                .execute(
                    "SELECT id FROM app_settings WHERE substr(id, 1, length('calendar_retired_connection:')) = 'calendar_retired_connection:'".into(),
                    vec![],
                )
                .await
                .map_err(super::failure)
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert!(retired_rows.is_empty());

    // Simulate desktop restart, then a fresh connection to the same mailbox.
    let service_after_restart = CalendarService::new(api_base, Arc::new(FixtureAuth));
    service_after_restart
        .reconcile(
            &runtime,
            desktop_runtime::deeplink::IntegrationCallback {
                integration_id: "outlook".into(),
                status: "success".into(),
                return_to: Some("calendar".into()),
                disconnected_connection_id: None,
                state: None,
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();

    let live_calendars = runtime
        .submit(|services| async move {
            services
                .executor
                .execute(
                    "SELECT connection_id, tracking_id_calendar, enabled FROM calendars WHERE deleted_at IS NULL".into(),
                    vec![],
                )
                .await
                .map_err(super::failure)
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(live_calendars.len(), 1);
    assert_eq!(live_calendars[0]["connection_id"], "outlook-fresh");
    assert_eq!(
        live_calendars[0]["tracking_id_calendar"],
        "track-alice-work"
    );
    assert_eq!(live_calendars[0]["enabled"], 0);

    server.join().unwrap();
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn calendar_retirement_failure_defers_provider_discovery_without_blocking_other_providers() {
    let root = tempfile::tempdir().unwrap();
    let runtime = runtime(root.path()).await;
    runtime
        .submit(|services| async move {
            for sql in [
                "INSERT INTO calendars (id, tracking_id_calendar, name, enabled, provider, source, color, connection_id) VALUES ('cal-outlook-old', 'track-outlook-primary', 'Work', 1, 'outlook', 'Alice Work', '#0078d4', 'outlook-old')",
                "INSERT INTO calendars (id, tracking_id_calendar, name, enabled, provider, source, color, connection_id) VALUES ('cal-google-1', 'track-google-primary', 'Personal', 0, 'google', 'alice@gmail.com', '#4285f4', 'google-1')",
                "CREATE TRIGGER fail_outlook_retire BEFORE UPDATE ON calendars WHEN OLD.provider = 'outlook' BEGIN SELECT RAISE(ABORT, 'simulated busy'); END",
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

    let (api_base, server) = spawn_json_server(vec![
        // Retry pass after the transient failure clears: Outlook replacement inherits selection.
        (
            "/calendar/outlook/list-calendars",
            json!({"value":[
                {"id":"track-outlook-primary","name":"Work","isDefaultCalendar":true,"owner":{"name":"Alice Work","address":"alice@work.com"}}
            ]}),
        ),
        ("/calendar/outlook/list-events", json!({"value":[]})),
    ]);

    let service = CalendarService::new(api_base, Arc::new(FixtureAuth));
    service
        .record_connection_owners(
            &runtime,
            &ServerConnections {
                account_id: Some("fixture-account".into()),
                connections: vec![
                    ServerConnection {
                        provider: CalendarProviderType::Outlook,
                        connection_id: "outlook-old".into(),
                        account_identity: Some("alice@work.com".into()),
                    },
                    ServerConnection {
                        provider: CalendarProviderType::Google,
                        connection_id: "google-1".into(),
                        account_identity: Some("alice@gmail.com".into()),
                    },
                ],
            },
        )
        .await
        .unwrap();
    service
        .mark_reconnect_replacement(
            &runtime,
            CalendarProviderType::Outlook,
            "fixture-account",
            "outlook-old",
        )
        .await
        .unwrap();

    let snapshot = ServerConnections {
        account_id: Some("fixture-account".into()),
        connections: vec![
            ServerConnection {
                provider: CalendarProviderType::Outlook,
                connection_id: "outlook-new".into(),
                account_identity: Some("alice@work.com".into()),
            },
            ServerConnection {
                provider: CalendarProviderType::Google,
                connection_id: "google-1".into(),
                account_identity: Some("alice@gmail.com".into()),
            },
        ],
    };

    // Outlook retirement fails: Outlook discovery must be deferred while Google proceeds.
    let (ready, deferred) = service
        .retire_missing_and_filter_connections(&runtime, &snapshot)
        .await
        .unwrap();
    assert_eq!(deferred.len(), 1);
    assert_eq!(deferred[0].0, CalendarProviderType::Outlook);
    assert_eq!(ready.len(), 1);
    assert_eq!(ready[0].provider, CalendarProviderType::Google);
    assert_eq!(ready[0].connection_id, "google-1");

    // Cached Outlook calendar remains intact and `outlook-new` was not created disabled.
    let before_retry = runtime
        .submit(|services| async move {
            services
                .executor
                .execute(
                    "SELECT id, connection_id, enabled FROM calendars WHERE provider = 'outlook' AND deleted_at IS NULL".into(),
                    vec![],
                )
                .await
                .map_err(super::failure)
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(before_retry.len(), 1);
    assert_eq!(before_retry[0]["id"], "cal-outlook-old");
    assert_eq!(before_retry[0]["connection_id"], "outlook-old");
    assert_eq!(before_retry[0]["enabled"], 1);

    // Once retirement can succeed, retrying retires `outlook-old` and inherits its selection.
    runtime
        .submit(|services| async move {
            services
                .executor
                .execute("DROP TRIGGER fail_outlook_retire".into(), vec![])
                .await
                .map_err(super::failure)?;
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    let (ready, deferred) = service
        .retire_missing_and_filter_connections(&runtime, &snapshot)
        .await
        .unwrap();
    assert!(deferred.is_empty());
    let outlook_ready: Vec<_> = ready
        .into_iter()
        .filter(|entry| entry.provider == CalendarProviderType::Outlook)
        .map(|entry| (entry.provider, entry.connection_id, entry.account_identity))
        .collect();
    service
        .sync_accounts_with_identities(&runtime, outlook_ready, None, CancellationToken::new())
        .await
        .unwrap();

    let after_retry = runtime
        .submit(|services| async move {
            services
                .executor
                .execute(
                    "SELECT id, connection_id, enabled FROM calendars WHERE provider = 'outlook' AND deleted_at IS NULL".into(),
                    vec![],
                )
                .await
                .map_err(super::failure)
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(after_retry.len(), 1);
    assert_eq!(after_retry[0]["id"], "cal-outlook-old");
    assert_eq!(after_retry[0]["connection_id"], "outlook-new");
    assert_eq!(after_retry[0]["enabled"], 1);

    server.join().unwrap();
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn calendar_refresh_rejects_stale_response_after_calendar_moves_to_replacement_connection() {
    let root = tempfile::tempdir().unwrap();
    let runtime = runtime(root.path()).await;
    let range_from: chrono::DateTime<chrono::Utc> = "2026-09-20T00:00:00Z".parse().unwrap();
    let range_to: chrono::DateTime<chrono::Utc> = "2026-09-25T00:00:00Z".parse().unwrap();
    runtime
        .submit(|services| async move {
            services
                .executor
                .execute(
                    "INSERT INTO calendars (id, tracking_id_calendar, name, enabled, provider, source, color, connection_id) VALUES ('cal-shared', 'track-primary', 'Work', 1, 'outlook', 'Alice Work', '#0078d4', 'outlook-old')".into(),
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

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let service = CalendarService::new(
        format!("http://{}", listener.local_addr().unwrap()).into(),
        Arc::new(FixtureAuth),
    );
    let (request_seen_tx, request_seen_rx) = tokio::sync::oneshot::channel::<()>();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let server = thread::spawn(move || {
        // Request 1 (stale `outlook-old`): wait until the test reassigns `cal-shared`, then return empty.
        let (mut socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let mut reader = BufReader::new(socket.try_clone().unwrap());
        let mut first = String::new();
        reader.read_line(&mut first).unwrap();
        assert!(first.contains("/calendar/outlook/list-events"));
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
        request_seen_tx.send(()).unwrap();
        release_rx.recv().unwrap();
        let response = json!({"value":[]}).to_string();
        write!(
            socket,
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}",
            response.len()
        )
        .unwrap();

        // Request 2 (current `outlook-new`): normal refresh commits cleanly.
        let (mut socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let mut reader = BufReader::new(socket.try_clone().unwrap());
        let mut first = String::new();
        reader.read_line(&mut first).unwrap();
        assert!(first.contains("/calendar/outlook/list-events"));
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
        let response = json!({"value":[
            {"id":"track-new-evt","subject":"Replacement Meeting","start":{"dateTime":"2026-09-21T10:00:00Z","timeZone":"UTC"},"end":{"dateTime":"2026-09-21T11:00:00Z","timeZone":"UTC"}},
            {"id":"track-updated-evt","subject":"Fresh Follow-Up","start":{"dateTime":"2026-09-22T10:00:00Z","timeZone":"UTC"},"end":{"dateTime":"2026-09-22T11:00:00Z","timeZone":"UTC"}}
        ]})
        .to_string();
        write!(
            socket,
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}",
            response.len()
        )
        .unwrap();
    });

    let stale_refresh = {
        let service = service.clone();
        let runtime = runtime.clone();
        tokio::spawn(async move {
            service
                .refresh(
                    &runtime,
                    "cal-shared".into(),
                    Some((range_from, range_to)),
                    CancellationToken::new(),
                )
                .await
        })
    };

    // Wait until the stale refresh has read `outlook-old` and sent its request.
    request_seen_rx.await.unwrap();

    // Simulate reconnect moving `cal-shared` to `outlook-new` and syncing a new meeting.
    runtime
        .submit(|services| async move {
            for sql in [
                "UPDATE calendars SET connection_id = 'outlook-new' WHERE id = 'cal-shared'",
                "INSERT INTO events (id, tracking_id_event, calendar_id, title, started_at, ended_at, provider) VALUES ('evt-from-new', 'track-new-evt', 'cal-shared', 'Replacement Meeting', '2026-09-21T10:00:00Z', '2026-09-21T11:00:00Z', 'outlook')",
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

    // Let the stale `outlook-old` response finish; it must fail the commit guard without deleting `evt-from-new`.
    release_tx.send(()).unwrap();
    let stale_result = stale_refresh.await.unwrap();
    assert!(matches!(stale_result, Err(ServiceError::Conflict)));

    let live_after_stale = runtime
        .submit(|services| async move {
            services
                .executor
                .execute(
                    "SELECT title FROM events WHERE calendar_id = 'cal-shared' AND deleted_at IS NULL ORDER BY title".into(),
                    vec![],
                )
                .await
                .map_err(super::failure)
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(live_after_stale.len(), 1);
    assert_eq!(live_after_stale[0]["title"], "Replacement Meeting");

    // A normal refresh on the current `outlook-new` connection still commits.
    service
        .refresh(
            &runtime,
            "cal-shared".into(),
            Some((range_from, range_to)),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let live_after_current = runtime
        .submit(|services| async move {
            services
                .executor
                .execute(
                    "SELECT title FROM events WHERE calendar_id = 'cal-shared' AND deleted_at IS NULL ORDER BY title".into(),
                    vec![],
                )
                .await
                .map_err(super::failure)
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    let titles: Vec<&str> = live_after_current
        .iter()
        .filter_map(|row| row["title"].as_str())
        .collect();
    assert_eq!(titles, ["Fresh Follow-Up", "Replacement Meeting"]);

    server.join().unwrap();
    runtime.shutdown().await.unwrap();
}

/// Onboarding's on-device choice leaves a signed-out profile with models that record and
/// summarize. It never replaces a choice made after it read the rows (signing in applies the
/// account's models) or one managed settings lock, and it fails rather than claim success.
#[tokio::test]
async fn onboarding_on_device_choice_saves_apple_speech_and_intelligence_unless_managed() {
    use crate::product::onboarding;
    async fn choices(runtime: &RuntimeHandle) -> [String; 4] {
        let preferences = crate::meeting::config::preferences(runtime).await.unwrap();
        [
            "current_stt_provider",
            "current_stt_model",
            "current_llm_provider",
            "current_llm_model",
        ]
        .map(|key| preferences.text(key))
    }
    async fn insert(
        runtime: &RuntimeHandle,
        tables: &'static [&'static str],
        id: &'static str,
        value: &'static str,
    ) {
        runtime
            .submit(move |services| async move {
                for table in tables {
                    services
                        .executor
                        .execute(
                            format!(
                                "INSERT OR REPLACE INTO {table} (id, value_json) VALUES (?, ?)"
                            ),
                            vec![json!(id), json!(value)],
                        )
                        .await
                        .map_err(super::failure)?;
                }
                Ok(())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
    }
    let root = tempfile::tempdir().unwrap();
    let fresh = runtime(root.path()).await;
    // An account signed in once the rows are read: its models apply, nothing is written.
    assert!(!onboarding::use_on_device(&fresh, || true).await.unwrap());
    assert_eq!(choices(&fresh).await, ["", "", "", ""]);
    // Models written after the read, before the identity shows: they stand and it fails.
    let hosted = onboarding::use_on_device(&fresh, || {
        futures::executor::block_on(insert(
            &fresh,
            &["app_settings"],
            "current_llm_provider",
            "\"anarlog\"",
        ));
        false
    })
    .await;
    assert!(hosted.is_err());
    assert_eq!(choices(&fresh).await, ["", "", "anarlog", ""]);
    assert!(onboarding::use_on_device(&fresh, || false).await.unwrap());
    assert_eq!(
        choices(&fresh).await,
        [
            "apple_speech",
            "apple-speech",
            "apple_foundation",
            "System Language Model"
        ]
    );
    fresh.shutdown().await.unwrap();

    let root = tempfile::tempdir().unwrap();
    let managed = runtime(root.path()).await;
    insert(
        &managed,
        &["app_settings", "managed_app_settings"],
        "current_llm_provider",
        "\"ollama\"",
    )
    .await;
    assert!(onboarding::use_on_device(&managed, || false).await.is_err());
    assert_eq!(choices(&managed).await, ["", "", "ollama", ""]);
    managed.shutdown().await.unwrap();

    let root = tempfile::tempdir().unwrap();
    let disabled = runtime(root.path()).await;
    insert(
        &disabled,
        &["app_settings"],
        "intelligence_disabled",
        "true",
    )
    .await;
    assert!(
        onboarding::use_on_device(&disabled, || false)
            .await
            .is_err()
    );
    assert_eq!(choices(&disabled).await, ["", "", "", ""]);
    disabled.shutdown().await.unwrap();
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

#[tokio::test]
async fn snapshot_omits_self_contact_when_note_has_no_transcript() {
    use crate::workspace::contacts::ops::{self, Write};

    let dir = tempfile::tempdir().unwrap();
    let runtime = runtime(dir.path()).await;
    runtime
        .submit(|services| async move {
            for sql in [
                "INSERT INTO sessions (id, title) VALUES ('s-note', 'Memo Only')",
                "INSERT INTO session_documents (id, session_id, body) VALUES ('d1', 's-note', '{\"type\":\"doc\",\"content\":[{\"type\":\"paragraph\"}]}')",
                "INSERT INTO humans (id, name, email, phone, memo) VALUES ('h-me', 'Jane Doe', 'private@example.com', '555-0100', 'private notes')",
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
    ops::submit(&runtime, Write::SetSelfHuman(Some("h-me".into())))
        .unwrap()
        .receive()
        .await
        .unwrap();

    let snap = data::snapshot(&runtime, desktop_runtime::SessionId("s-note".into()))
        .await
        .unwrap();
    assert_eq!(snap.self_human_id, None);
    assert!(snap.humans.is_empty());
    let serialized = serde_json::to_string(&snap).unwrap();
    assert!(!serialized.contains("private@example.com"));
    assert!(!serialized.contains("self_human_id"));
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn snapshot_strips_legacy_session_self_human_id_while_import_preserves_legacy_fallback() {
    use crate::meeting::store::TranscriptStore;

    let src_dir = tempfile::tempdir().unwrap();
    let src_runtime = runtime(src_dir.path()).await;
    src_runtime
        .submit(|services| async move {
            for sql in [
                r#"INSERT INTO sessions (id, title, metadata_json) VALUES ('s-stale', 'Stale Meta', '{"self_human_id":"h-stale","custom":"keep"}')"#,
                "INSERT INTO humans (id, name) VALUES ('h-stale', 'Stale Owner')",
                r#"INSERT INTO transcripts (id, session_id, started_at_ms, ended_at_ms, words_json)
                   VALUES ('t1', 's-stale', 0, 1000, '[{"id":"w1","text":"My line.","start_ms":0,"end_ms":200,"channel":0}]')"#,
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

    // With "This is me" unset, snapshot strips legacy session.metadata_json.self_human_id while
    // preserving other metadata fields.
    let snap = data::snapshot(&src_runtime, desktop_runtime::SessionId("s-stale".into()))
        .await
        .unwrap();
    assert_eq!(snap.self_human_id, None);
    let exported_meta: Value =
        serde_json::from_str(snap.session["metadata_json"].as_str().unwrap()).unwrap();
    assert!(exported_meta.get("self_human_id").is_none());
    assert_eq!(exported_meta["custom"], "keep");
    src_runtime.shutdown().await.unwrap();

    // Reimporting the snapshot into a DB that knows h-stale must keep the transcript anonymous
    // ("You") instead of restoring h-stale from stale session metadata.
    let dest_dir = tempfile::tempdir().unwrap();
    let dest_runtime = runtime(dest_dir.path()).await;
    dest_runtime
        .submit(|services| async move {
            services
                .executor
                .execute(
                    "INSERT INTO humans (id, name) VALUES ('h-stale', 'Stale Owner'), ('h-legacy', 'Legacy Owner')"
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
    data::import_meetings(&dest_runtime, vec![snap.clone()], CancellationToken::new())
        .await
        .unwrap();
    let loaded = TranscriptStore(dest_runtime.clone())
        .load(
            desktop_runtime::SessionId("s-stale".into()),
            CancellationToken::new(),
        )
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(loaded.segments[0].speaker_label, "You");

    // Genuine legacy export files that only stored self_human_id in session.metadata_json must
    // still be honored on import and stripped from the stored session metadata.
    let mut legacy = snap;
    legacy.session["id"] = json!("s-legacy");
    legacy.session["metadata_json"] = json!(r#"{"self_human_id":"h-legacy","custom":"old"}"#);
    legacy.transcripts[0]["id"] = json!("t-legacy");
    legacy.transcripts[0]["session_id"] = json!("s-legacy");
    legacy.self_human_id = None;
    data::import_meetings(&dest_runtime, vec![legacy], CancellationToken::new())
        .await
        .unwrap();
    let legacy_loaded = TranscriptStore(dest_runtime.clone())
        .load(
            desktop_runtime::SessionId("s-legacy".into()),
            CancellationToken::new(),
        )
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(legacy_loaded.segments[0].speaker_label, "Legacy Owner");
    let stored_meta = dest_runtime
        .submit(|services| async move {
            services
                .executor
                .execute(
                    "SELECT metadata_json FROM sessions WHERE id = 's-legacy'".into(),
                    vec![],
                )
                .await
                .map_err(super::failure)
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    let parsed_meta: Value =
        serde_json::from_str(stored_meta[0]["metadata_json"].as_str().unwrap()).unwrap();
    assert!(parsed_meta.get("self_human_id").is_none());
    assert_eq!(parsed_meta["custom"], "old");
    dest_runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn importing_meeting_rejects_soft_deleted_existing_speaker_contact_with_conflict() {
    use crate::workspace::contacts::ops::{self, Write};

    let src_dir = tempfile::tempdir().unwrap();
    let src_runtime = runtime(src_dir.path()).await;
    src_runtime
        .submit(|services| async move {
            for sql in [
                "INSERT INTO sessions (id, title) VALUES ('s-del', 'Solo Note')",
                "INSERT INTO humans (id, name) VALUES ('h-jane', 'Jane Doe')",
                r#"INSERT INTO transcripts (id, session_id, started_at_ms, ended_at_ms, words_json)
                   VALUES ('t-del', 's-del', 0, 1000, '[{"id":"w1","text":"Solo line.","start_ms":0,"end_ms":200,"channel":0}]')"#,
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
    ops::submit(&src_runtime, Write::SetSelfHuman(Some("h-jane".into())))
        .unwrap()
        .receive()
        .await
        .unwrap();
    let snap = data::snapshot(&src_runtime, desktop_runtime::SessionId("s-del".into()))
        .await
        .unwrap();
    src_runtime.shutdown().await.unwrap();

    // Destination already has a soft-deleted row for h-jane: speaker-only import must fail with
    // Conflict instead of silently reusing the tombstoned contact.
    let dest_dir = tempfile::tempdir().unwrap();
    let dest_runtime = runtime(dest_dir.path()).await;
    dest_runtime
        .submit(|services| async move {
            services
                .executor
                .execute(
                    "INSERT INTO humans (id, name, deleted_at) VALUES ('h-jane', 'Deleted Jane', '2026-12-01T00:00:00.000Z')"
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

    let err = data::import_meetings(&dest_runtime, vec![snap], CancellationToken::new())
        .await
        .unwrap_err();
    assert!(matches!(err, ServiceError::Conflict), "{err:?}");

    let rows = dest_runtime
        .submit(|services| async move {
            let sessions = services
                .executor
                .execute("SELECT id FROM sessions WHERE id = 's-del'".into(), vec![])
                .await
                .map_err(super::failure)?;
            let humans = services
                .executor
                .execute(
                    "SELECT deleted_at FROM humans WHERE id = 'h-jane'".into(),
                    vec![],
                )
                .await
                .map_err(super::failure)?;
            Ok((sessions, humans))
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert!(rows.0.is_empty());
    assert!(rows.1[0]["deleted_at"].as_str().is_some());
    dest_runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn speaker_only_import_allows_later_participant_upgrade_unless_locally_edited() {
    use crate::meeting::store::TranscriptStore;
    use crate::workspace::contacts::ops::{self, Write};

    let src_dir = tempfile::tempdir().unwrap();
    let src_runtime = runtime(src_dir.path()).await;
    src_runtime
        .submit(|services| async move {
            for sql in [
                "INSERT INTO sessions (id, title) VALUES ('s-solo', 'Solo'), ('s-part', 'With Jane'), ('s-part-2', 'Later Jane')",
                "INSERT INTO humans (id, name, updated_at) VALUES ('h-jane', 'Jane', '2026-12-01T00:00:00.000Z')",
                r#"INSERT INTO transcripts (id, session_id, started_at_ms, ended_at_ms, words_json)
                   VALUES ('t-solo', 's-solo', 0, 1000, '[{"id":"w1","text":"Solo update.","start_ms":0,"end_ms":200,"channel":0}]')"#,
                r#"INSERT INTO transcripts (id, session_id, started_at_ms, ended_at_ms, words_json)
                   VALUES ('t-part', 's-part', 0, 1000, '[{"id":"w2","text":"Participant update.","start_ms":0,"end_ms":200,"channel":0}]')"#,
                "INSERT INTO session_participants (id, session_id, human_id, display_name) VALUES ('p1', 's-part', 'h-jane', 'Jane Doe'), ('p2', 's-part-2', 'h-jane', 'Jane Third')",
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
    ops::submit(&src_runtime, Write::SetSelfHuman(Some("h-jane".into())))
        .unwrap()
        .receive()
        .await
        .unwrap();
    let solo_snap = data::snapshot(&src_runtime, desktop_runtime::SessionId("s-solo".into()))
        .await
        .unwrap();

    // Rename Jane and export a participant note.
    src_runtime
        .submit(|services| async move {
            services
                .executor
                .execute(
                    "UPDATE humans SET name = 'Jane Doe', email = 'jane@example.com', updated_at = '2026-12-02T00:00:00.000Z' WHERE id = 'h-jane'"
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
    let participant_snap =
        data::snapshot(&src_runtime, desktop_runtime::SessionId("s-part".into()))
            .await
            .unwrap();

    // Rename Jane a third time and export another participant note.
    src_runtime
        .submit(|services| async move {
            services
                .executor
                .execute(
                    "UPDATE humans SET name = 'Jane Third', updated_at = '2026-12-03T00:00:00.000Z' WHERE id = 'h-jane'"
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
    let second_participant_snap =
        data::snapshot(&src_runtime, desktop_runtime::SessionId("s-part-2".into()))
            .await
            .unwrap();
    src_runtime.shutdown().await.unwrap();

    // 1) Importing a solo note then a separate participant note upgrades the untouched
    // speaker-only contact in place, clears the internal tracking entry, and blocks subsequent
    // conflicting participant imports.
    let upgrade_dir = tempfile::tempdir().unwrap();
    let upgrade_runtime = runtime(upgrade_dir.path()).await;
    data::import_meetings(
        &upgrade_runtime,
        vec![solo_snap.clone()],
        CancellationToken::new(),
    )
    .await
    .unwrap();
    let exported_after_solo = data::snapshot(
        &upgrade_runtime,
        desktop_runtime::SessionId("s-solo".into()),
    )
    .await
    .unwrap();
    assert!(
        !serde_json::to_string(&exported_after_solo)
            .unwrap()
            .contains("speaker_only_imported_humans")
    );

    data::import_meetings(
        &upgrade_runtime,
        vec![participant_snap.clone()],
        CancellationToken::new(),
    )
    .await
    .unwrap();
    let upgraded_human = upgrade_runtime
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
    assert_eq!(upgraded_human[0]["name"].as_str(), Some("Jane Doe"));
    assert_eq!(
        upgraded_human[0]["email"].as_str(),
        Some("jane@example.com")
    );
    assert_eq!(
        data::setting_value(&upgrade_runtime, "speaker_only_imported_humans".into())
            .await
            .unwrap(),
        None
    );
    for session_id in ["s-solo", "s-part"] {
        let loaded = TranscriptStore(upgrade_runtime.clone())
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

    // Once upgraded to a full participant contact, a later conflicting participant import must
    // still raise ServiceError::Conflict.
    let third_err = data::import_meetings(
        &upgrade_runtime,
        vec![second_participant_snap],
        CancellationToken::new(),
    )
    .await
    .unwrap_err();
    assert!(matches!(third_err, ServiceError::Conflict), "{third_err:?}");
    upgrade_runtime.shutdown().await.unwrap();

    // 2) If the user locally edits the speaker-only imported contact before importing the
    // participant note, preserve ServiceError::Conflict and keep the local edit intact.
    let edited_dir = tempfile::tempdir().unwrap();
    let edited_runtime = runtime(edited_dir.path()).await;
    data::import_meetings(&edited_runtime, vec![solo_snap], CancellationToken::new())
        .await
        .unwrap();
    edited_runtime
        .submit(|services| async move {
            services
                .executor
                .execute(
                    "UPDATE humans SET name = 'Jane Local Edit' WHERE id = 'h-jane'".into(),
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
    let conflict = data::import_meetings(
        &edited_runtime,
        vec![participant_snap],
        CancellationToken::new(),
    )
    .await
    .unwrap_err();
    assert!(matches!(conflict, ServiceError::Conflict), "{conflict:?}");
    let kept = edited_runtime
        .submit(|services| async move {
            services
                .executor
                .execute("SELECT name FROM humans WHERE id = 'h-jane'".into(), vec![])
                .await
                .map_err(super::failure)
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
    assert_eq!(kept[0]["name"].as_str(), Some("Jane Local Edit"));
    edited_runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn older_participant_import_preserves_newer_speaker_only_contact_details() {
    use crate::workspace::contacts::ops::{self, Write};

    let src_dir = tempfile::tempdir().unwrap();
    let src_runtime = runtime(src_dir.path()).await;
    src_runtime
        .submit(|services| async move {
            for sql in [
                "INSERT INTO sessions (id, title) VALUES ('s-part-old', 'Earlier Participant'), ('s-solo-1', 'Newer Solo 1'), ('s-solo-2', 'Newer Solo 2'), ('s-part-new', 'Later Participant')",
                "INSERT INTO humans (id, name, phone, updated_at) VALUES ('h-jane', 'Jane', '', '2026-12-01T00:00:00.000Z')",
                r#"INSERT INTO transcripts (id, session_id, started_at_ms, ended_at_ms, words_json)
                   VALUES ('t-part-old', 's-part-old', 0, 1000, '[{"id":"w1","text":"Old participant line.","start_ms":0,"end_ms":200,"channel":0}]')"#,
                r#"INSERT INTO transcripts (id, session_id, started_at_ms, ended_at_ms, words_json)
                   VALUES ('t-solo-1', 's-solo-1', 0, 1000, '[{"id":"w2","text":"Newer solo 1.","start_ms":0,"end_ms":200,"channel":0}]')"#,
                r#"INSERT INTO transcripts (id, session_id, started_at_ms, ended_at_ms, words_json)
                   VALUES ('t-solo-2', 's-solo-2', 0, 1000, '[{"id":"w3","text":"Newer solo 2.","start_ms":0,"end_ms":200,"channel":0}]')"#,
                "INSERT INTO session_participants (id, session_id, human_id, display_name) VALUES ('p-old', 's-part-old', 'h-jane', 'Jane'), ('p-new', 's-part-new', 'h-jane', 'Jane Third')",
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
    ops::submit(&src_runtime, Write::SetSelfHuman(Some("h-jane".into())))
        .unwrap()
        .receive()
        .await
        .unwrap();
    let older_participant_snap = data::snapshot(
        &src_runtime,
        desktop_runtime::SessionId("s-part-old".into()),
    )
    .await
    .unwrap();

    // Jane adds her phone number before exporting solo recordings.
    src_runtime
        .submit(|services| async move {
            services
                .executor
                .execute(
                    "UPDATE humans SET name = 'Jane Doe', phone = '555-0100', updated_at = '2026-12-02T00:00:00.000Z' WHERE id = 'h-jane'"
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
    let newer_solo_1 = data::snapshot(&src_runtime, desktop_runtime::SessionId("s-solo-1".into()))
        .await
        .unwrap();
    let newer_solo_2 = data::snapshot(&src_runtime, desktop_runtime::SessionId("s-solo-2".into()))
        .await
        .unwrap();

    src_runtime
        .submit(|services| async move {
            services
                .executor
                .execute(
                    "UPDATE humans SET name = 'Jane Third', phone = '555-0199', updated_at = '2026-12-03T00:00:00.000Z' WHERE id = 'h-jane'"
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
    let later_participant_snap = data::snapshot(
        &src_runtime,
        desktop_runtime::SessionId("s-part-new".into()),
    )
    .await
    .unwrap();
    src_runtime.shutdown().await.unwrap();

    let read_jane = |rt: &RuntimeHandle| {
        let rt = rt.clone();
        async move {
            let rows = rt
                .submit(|services| async move {
                    services
                        .executor
                        .execute(
                            "SELECT name, phone, updated_at FROM humans WHERE id = 'h-jane'".into(),
                            vec![],
                        )
                        .await
                        .map_err(super::failure)
                })
                .unwrap()
                .receive()
                .await
                .unwrap();
            (
                rows[0]["name"].as_str().unwrap().to_owned(),
                rows[0]["phone"].as_str().unwrap().to_owned(),
                rows[0]["updated_at"].as_str().unwrap().to_owned(),
            )
        }
    };

    // 1) Cross-import reverse order: importing an older participant export after a newer
    // speaker-only export must keep Jane's newer contact details and untrack the contact.
    let cross_dir = tempfile::tempdir().unwrap();
    let cross_runtime = runtime(cross_dir.path()).await;
    data::import_meetings(
        &cross_runtime,
        vec![newer_solo_1.clone()],
        CancellationToken::new(),
    )
    .await
    .unwrap();
    data::import_meetings(
        &cross_runtime,
        vec![older_participant_snap.clone()],
        CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(
        read_jane(&cross_runtime).await,
        (
            "Jane Doe".into(),
            "555-0100".into(),
            "2026-12-02T00:00:00.000Z".into()
        )
    );
    assert_eq!(
        data::setting_value(&cross_runtime, "speaker_only_imported_humans".into())
            .await
            .unwrap(),
        None
    );
    let later_err = data::import_meetings(
        &cross_runtime,
        vec![later_participant_snap],
        CancellationToken::new(),
    )
    .await
    .unwrap_err();
    assert!(matches!(later_err, ServiceError::Conflict), "{later_err:?}");
    cross_runtime.shutdown().await.unwrap();

    // 2) Batched tracked-existing upgrade path: DB already has tracked newer speaker-only row,
    // and the follow-up batch carries another speaker-only note before the older participant note.
    let tracked_batch_dir = tempfile::tempdir().unwrap();
    let tracked_batch_runtime = runtime(tracked_batch_dir.path()).await;
    data::import_meetings(
        &tracked_batch_runtime,
        vec![newer_solo_1.clone()],
        CancellationToken::new(),
    )
    .await
    .unwrap();
    data::import_meetings(
        &tracked_batch_runtime,
        vec![newer_solo_2, older_participant_snap.clone()],
        CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(
        read_jane(&tracked_batch_runtime).await,
        (
            "Jane Doe".into(),
            "555-0100".into(),
            "2026-12-02T00:00:00.000Z".into()
        )
    );
    assert_eq!(
        data::setting_value(
            &tracked_batch_runtime,
            "speaker_only_imported_humans".into()
        )
        .await
        .unwrap(),
        None
    );
    tracked_batch_runtime.shutdown().await.unwrap();

    // 3) Batched fresh-insert path: importing newer solo then older participant in one batch
    // must keep Jane's newer phone number.
    let fresh_batch_dir = tempfile::tempdir().unwrap();
    let fresh_batch_runtime = runtime(fresh_batch_dir.path()).await;
    data::import_meetings(
        &fresh_batch_runtime,
        vec![newer_solo_1.clone(), older_participant_snap.clone()],
        CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(
        read_jane(&fresh_batch_runtime).await,
        (
            "Jane Doe".into(),
            "555-0100".into(),
            "2026-12-02T00:00:00.000Z".into()
        )
    );
    assert_eq!(
        data::setting_value(&fresh_batch_runtime, "speaker_only_imported_humans".into())
            .await
            .unwrap(),
        None
    );
    fresh_batch_runtime.shutdown().await.unwrap();

    // 4) Revision comparison parses RFC 3339 offsets instead of raw string order and rejects
    // equal or missing timestamps when fields differ.
    let tz_dir = tempfile::tempdir().unwrap();
    let tz_runtime = runtime(tz_dir.path()).await;
    data::import_meetings(&tz_runtime, vec![newer_solo_1], CancellationToken::new())
        .await
        .unwrap();

    let mut equal_instant = older_participant_snap.clone();
    equal_instant.humans[0]["updated_at"] = json!("2026-12-02T09:00:00+09:00");
    let eq_err = data::import_meetings(&tz_runtime, vec![equal_instant], CancellationToken::new())
        .await
        .unwrap_err();
    assert!(matches!(eq_err, ServiceError::Conflict), "{eq_err:?}");

    let mut missing_ts = older_participant_snap.clone();
    missing_ts.humans[0]["updated_at"] = json!("");
    let missing_err =
        data::import_meetings(&tz_runtime, vec![missing_ts], CancellationToken::new())
            .await
            .unwrap_err();
    assert!(
        matches!(missing_err, ServiceError::Conflict),
        "{missing_err:?}"
    );

    // 2026-12-02T08:00:00+09:00 == 2026-12-01T23:00:00Z (older than 2026-12-02T00:00:00Z even
    // though its string sorts after it).
    let mut older_offset = older_participant_snap;
    older_offset.humans[0]["updated_at"] = json!("2026-12-02T08:00:00+09:00");
    data::import_meetings(&tz_runtime, vec![older_offset], CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(
        read_jane(&tz_runtime).await,
        (
            "Jane Doe".into(),
            "555-0100".into(),
            "2026-12-02T00:00:00.000Z".into()
        )
    );
    tz_runtime.shutdown().await.unwrap();
}

#[test]
fn transcript_export_skips_orphaned_speaker_hints() {
    let mut meeting = data::CanonicalMeeting {
        version: 1,
        session: json!({"id": "s", "title": "Orphaned Hints", "metadata_json": "{}"}),
        documents: Vec::new(),
        transcripts: vec![json!({
            "id": "t",
            "session_id": "s",
            "source": "live",
            "started_at_ms": 0,
            "words_json": json!([
                {"id": "w1", "text": "Hello", "start_ms": 0, "end_ms": 100, "channel": 1},
                {"id": "w2", "text": "world", "start_ms": 100, "end_ms": 200, "channel": 1},
            ]).to_string(),
            "speaker_hints_json": json!([
                {"id": "w1:provider_speaker_index", "word_id": "w1", "type": "provider_speaker_index", "value": json!({"channel": 1, "speaker_index": 0}).to_string()},
                {"id": "w2:provider_speaker_index", "word_id": "w2", "type": "provider_speaker_index", "value": json!({"channel": 1, "speaker_index": 0}).to_string()},
                {"id": "deleted:provider_speaker_index", "word_id": "deleted-word", "type": "provider_speaker_index", "value": json!({"channel": 1, "speaker_index": 0}).to_string()},
                {"id": "orphaned-anchor", "word_id": "deleted-anchor", "type": "user_speaker_assignment", "value": json!({"human_id": "h-bob"}).to_string()},
                {"id": "assign-alice", "word_id": "w1", "type": "user_speaker_assignment", "value": json!({"human_id": "h-alice", "channel": 1, "speaker_index": 0}).to_string()},
            ]).to_string(),
        })],
        participants: Vec::new(),
        humans: vec![
            json!({"id": "h-alice", "name": "Alice"}),
            json!({"id": "h-bob", "name": "Bob"}),
        ],
        self_human_id: None,
    };

    let exported = export::content(
        &meeting,
        &ExportOptions {
            transcript: true,
            ..Default::default()
        },
    )
    .unwrap();
    let items = exported.transcript.unwrap().items;
    assert_eq!(items.len(), 1, "{items:?}");
    assert_eq!(items[0].speaker.as_deref(), Some("Alice"));
    assert_eq!(items[0].text, "Hello world");

    // Unknown speaker hint types are still rejected so canonical JSON preserves them.
    meeting.transcripts[0]["speaker_hints_json"] = json!([
        {"id": "unknown", "word_id": "w1", "type": "future_hint", "value": "{}"},
    ])
    .to_string()
    .into();
    let err = export::content(
        &meeting,
        &ExportOptions {
            transcript: true,
            ..Default::default()
        },
    )
    .unwrap_err();
    assert!(err.to_string().contains("Unknown speaker hint"), "{err}");
}
