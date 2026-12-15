use std::{
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    sync::Arc,
    time::Duration,
};

use chrono::NaiveDate;
use desktop_runtime::{CancellationToken, Profile, RuntimeHandle, ServiceError, SessionId};
use futures::executor::block_on;
use serde_json::{Value, json};

use super::{
    automations::{self, Step, StepType, Target, Workflow},
    calendar::{Clock, by_day, load_calendar, month_days},
    folders,
    navigation::Route,
    notes::{self, NoteCommand},
    picker::{self, ENTITIES_QUERY, NOTES_QUERY, load_recent, save_recent},
    pins, search,
    shell::StartupNoteList,
    templates, undo_delete,
};
use crate::product::settings;

const AUTOMATIONS_ONLY: super::automation_runner::BriefAccess =
    super::automation_runner::BriefAccess {
        auto: false,
        automations: true,
    };

/// A channel run reads and writes the shipping app's own pinned tabs and recently opened
/// notes in `store.json`, so they carry over and a rollback keeps any change.
#[test]
fn channel_pins_and_recent_notes_live_in_shipping_store_json() {
    use anlg_desktop_identity::store_json::StoreJson;
    block_on(async {
        let (directory, runtime) = start().await;
        let store = Arc::new(StoreJson::at(directory.path().join("store.json")));
        let shipping_pins = json!([
            {"type": "sessions", "id": "note", "state": {"view": null}, "pinned": true},
            {"type": "settings", "state": {"tab": "calendar"}, "pinned": true},
        ]);
        store
            .set("desktop", "PinnedTabs", json!(shipping_pins.to_string()))
            .unwrap();
        store
            .set("desktop", "RecentlyOpenedSessions", json!(r#"["b","a"]"#))
            .unwrap();

        let (base, routes) = pins::load(&runtime, Some(store.clone()))
            .unwrap()
            .receive()
            .await
            .unwrap();
        assert_eq!(
            routes,
            vec![
                Route::Session(SessionId("note".into())),
                Route::settings("calendar")
            ]
        );
        let pinned: Arc<[Route]> = vec![Route::Contacts].into();
        pins::save(&runtime, Some(store.clone()), base.clone(), pinned)
            .unwrap()
            .receive()
            .await
            .unwrap();
        let written: Value = serde_json::from_str(
            store
                .get("desktop", "PinnedTabs")
                .unwrap()
                .unwrap()
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(written, json!([{"type": "contacts", "pinned": true}]));
        assert!(matches!(
            pins::save(&runtime, Some(store.clone()), base, Arc::from([]))
                .unwrap()
                .receive()
                .await,
            Err(ServiceError::Conflict)
        ));

        let recent = load_recent(&runtime, Some(store.clone()), CancellationToken::new())
            .unwrap()
            .receive()
            .await
            .unwrap();
        assert_eq!(recent, vec![SessionId("b".into()), SessionId("a".into())]);
        save_recent(&runtime, Some(store.clone()), vec![SessionId("c".into())])
            .unwrap()
            .receive()
            .await
            .unwrap();
        assert_eq!(
            store.get("desktop", "RecentlyOpenedSessions").unwrap(),
            Some(json!(r#"["c"]"#))
        );
        runtime.shutdown().await.unwrap();
    });
}

#[test]
fn pins_use_cas_and_malformed_storage_cannot_become_empty_success() {
    block_on(async {
        let (_directory, runtime) = start().await;
        let (base, routes) = pins::load(&runtime, None).unwrap().receive().await.unwrap();
        assert!(routes.is_empty());
        let routes: Arc<[Route]> = vec![Route::Contacts, Route::Calendar].into();
        pins::save(&runtime, None, base.clone(), routes.clone())
            .unwrap()
            .receive()
            .await
            .unwrap();
        assert!(matches!(
            pins::save(&runtime, None, base, Arc::from([]))
                .unwrap()
                .receive()
                .await,
            Err(ServiceError::Conflict)
        ));
        let (_, restored) = pins::load(&runtime, None).unwrap().receive().await.unwrap();
        assert_eq!(restored.as_slice(), routes.as_ref());
        execute(
            &runtime,
            "UPDATE app_settings SET value_json = '{broken' WHERE id = 'gpui_pinned_tabs'",
            vec![],
        )
        .await;
        assert!(pins::load(&runtime, None).unwrap().receive().await.is_err());
        let raw = execute(
            &runtime,
            "SELECT value_json FROM app_settings WHERE id = 'gpui_pinned_tabs'",
            vec![],
        )
        .await;
        assert_eq!(raw[0]["value_json"], "{broken");
        runtime.shutdown().await.unwrap();
    });
}

#[test]
fn picker_scopes_shared_cache_to_viewer_and_deduplicates_managed_local_notes() {
    block_on(async {
        let (_directory, runtime) = start().await;
        execute(&runtime,"INSERT INTO sessions(id,title,created_at) VALUES ('local','Local','2024-01-01'),('older','Older','2023-01-01T00:00:00Z')",vec![]).await;
        for (share, viewer, session, managed) in [
            ("duplicate", "viewer", "local", 1),
            ("shared", "viewer", "remote", 0),
            ("other-account", "other", "remote2", 0),
        ] {
            execute(&runtime,"INSERT INTO shared_session_cache(share_id,viewer_user_id,workspace_id,session_id,content_revision,access_version,published_at,title,manage_access) VALUES (?,?,'workspace',?,1,1,'2025-01-01',?,?)",
                vec![json!(share),json!(viewer),json!(session),json!(share),json!(managed)]).await;
        }
        let ids = |rows: Vec<Value>| {
            rows.iter()
                .map(|row| row["id"].as_str().unwrap().to_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            ids(execute(&runtime, NOTES_QUERY, vec![json!("viewer")]).await),
            ["shared", "local", "older"]
        );
        assert_eq!(
            ids(execute(&runtime, NOTES_QUERY, vec![Value::Null]).await),
            ["local", "older"]
        );
        execute(
            &runtime,
            "UPDATE sessions SET deleted_at='deleted' WHERE id='local'",
            vec![],
        )
        .await;
        assert_eq!(
            ids(execute(&runtime, NOTES_QUERY, vec![json!("viewer")]).await),
            ["duplicate", "shared", "older"]
        );
        runtime.shutdown().await.unwrap();
    });
}

/// Cmd-K found notes by title only, so a participant's name or email typed into it listed nothing.
#[test]
fn picker_finds_notes_by_their_participants_names_and_emails() {
    block_on(async {
        let (_directory, runtime) = start().await;
        execute(&runtime, "INSERT INTO sessions(id,title,created_at) VALUES ('call','Weekly sync','2024-01-03'),('guest','Planning','2024-01-02'),('left','Retro','2024-01-01')", vec![]).await;
        execute(&runtime, "INSERT INTO humans(id,name,email) VALUES ('dana','','danak.whitfield@example.com'),('omar','Omar Lindqvist','omar@example.com')", vec![]).await;
        execute(&runtime, "INSERT INTO session_participants(id,session_id,human_id,display_name,email,source,deleted_at) VALUES
            ('p1','call','dana','','','',NULL),
            ('p2','guest','','Mina Castell','mina.castell@example.net','auto',NULL),
            ('p3','left','omar','','','excluded',NULL),
            ('p4','left','','Sam Ortiz','','','deleted')", vec![]).await;
        let notes = execute(&runtime, NOTES_QUERY, vec![Value::Null])
            .await
            .iter()
            .map(picker::note)
            .collect::<Vec<_>>();
        let titles = |query: &str| {
            search::rows(&notes, &[], query)
                .into_iter()
                .filter_map(|row| match row {
                    search::Row::Note { note, .. } => Some(note.title.to_string()),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(titles("dana"), ["Weekly sync"]);
        assert_eq!(titles("castell"), ["Planning"]);
        assert!(titles("omar").is_empty());
        assert!(titles("sam").is_empty());
        runtime.shutdown().await.unwrap();
    });
}

/// Cmd-K lists the people the Contacts list shows: every contact but the library's owner.
#[test]
fn picker_people_are_the_contacts_except_the_owner_sorted_by_name() {
    block_on(async {
        let (_directory, runtime) = start().await;
        execute(
            &runtime,
            "INSERT INTO humans(id,owner_user_id,name,email,deleted_at) VALUES
            ('me','me','Avery Quinn','avery@example.com',NULL),
            ('omar','me','Omar Lindqvist','omar@example.com',NULL),
            ('mail','me','','dana.whitfield@example.com',NULL),
            ('gone','me','Sam Ortiz','','2024-01-01')",
            vec![],
        )
        .await;
        let people = |rows: Vec<Value>| rows.iter().map(picker::entity).collect::<Vec<_>>();
        let ids = |people: &[search::Entity]| {
            people
                .iter()
                .map(|person| person.id.to_string())
                .collect::<Vec<_>>()
        };
        let local = people(execute(&runtime, ENTITIES_QUERY, vec![Value::Null]).await);
        assert_eq!(ids(&local), ["mail", "omar"]);
        let signed_in = people(execute(&runtime, ENTITIES_QUERY, vec![json!("omar")]).await);
        assert_eq!(ids(&signed_in), ["me", "mail"]);
        let found = search::rows_for_locale(&[], &local, &[], "whitfield", "en")
            .into_iter()
            .filter_map(|row| match row {
                search::Row::Entity(person) => Some(person.id.to_string()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(found, ["mail"]);
        runtime.shutdown().await.unwrap();
    });
}

/// Cmd-K lists the folders that have a page (catalog rows) and every organization, each found by
/// its own words and opened on its page.
#[test]
fn picker_entities_include_catalog_folders_and_organizations() {
    block_on(async {
        let (_directory, runtime) = start().await;
        execute(
            &runtime,
            "INSERT INTO folders(id,path,deleted_at) VALUES
            ('f-clients','Clients',NULL),('f-acme','Clients/Acme',NULL),
            ('f-gone','Clients/Gone','2024-01-01'),('f-blank','',NULL),
            ('f-home','Team@Home/Projects/Notes',NULL)",
            vec![],
        )
        .await;
        execute(
            &runtime,
            "INSERT INTO sessions(id,title,folder_path) VALUES ('loose','Retro','Loose')",
            vec![],
        )
        .await;
        execute(&runtime, "INSERT INTO organizations(id,name,deleted_at) VALUES
            ('o-north','Northwind Traders',NULL),('o-kr','한빛상사',NULL),('o-at','Coffee@Harbor',NULL),('o-gone','Gone Inc','2024-01-01')", vec![]).await;
        let entities = execute(&runtime, ENTITIES_QUERY, vec![Value::Null])
            .await
            .iter()
            .map(picker::entity)
            .collect::<Vec<_>>();
        assert_eq!(
            entities
                .iter()
                .map(|entity| (entity.kind, &*entity.id, &*entity.label, &*entity.hint))
                .collect::<Vec<_>>(),
            [
                (search::Kind::Folder, "f-clients", "Clients", ""),
                (search::Kind::Folder, "f-acme", "Acme", "Clients"),
                (search::Kind::Organization, "o-at", "Coffee@Harbor", ""),
                (
                    search::Kind::Organization,
                    "o-north",
                    "Northwind Traders",
                    ""
                ),
                (
                    search::Kind::Folder,
                    "f-home",
                    "Notes",
                    "Team@Home/Projects"
                ),
                (search::Kind::Organization, "o-kr", "한빛상사", ""),
            ]
        );
        let opens = |query: &str| {
            search::rows_for_locale(&[], &entities, &[], query, "en")
                .iter()
                .filter_map(search::Row::destination)
                .map(|(route, _)| route)
                .collect::<Vec<_>>()
        };
        assert_eq!(opens("acme"), [Route::Folder("f-acme".into())]);
        assert_eq!(opens("north"), [Route::Organization("o-north".into())]);
        assert_eq!(opens("한빛"), [Route::Organization("o-kr".into())]);
        assert!(opens("loose").is_empty());
        assert_eq!(opens("projects"), [Route::Folder("f-home".into())]);
        assert_eq!(opens("harbor"), [Route::Organization("o-at".into())]);
        runtime.shutdown().await.unwrap();
    });
}

/// A runtime that stays opening until the returned lock file is closed, as while another app
/// still holds the profile.
fn opening_runtime(directory: &tempfile::TempDir) -> (RuntimeHandle, std::fs::File) {
    let held =
        std::fs::File::create(directory.path().join("com.hyprnote.staging.running.lock")).unwrap();
    held.try_lock().unwrap();
    let (runtime, _ready) = RuntimeHandle::start_with(
        Profile {
            database: directory.path().join("workspace.sqlite"),
        },
        desktop_runtime::Startup {
            lock_wait: std::time::Duration::from_secs(30),
            ..desktop_runtime::Startup::shipping(
                directory.path().to_path_buf(),
                "com.hyprnote.staging",
            )
        },
    )
    .unwrap();
    (runtime, held)
}

/// The note list read at launch starts while the library is still opening. It must wait for the
/// library instead of failing, which would leave the window to read the list after its first frame.
#[test]
fn launch_note_list_waits_for_the_library_to_open() {
    let directory = tempfile::tempdir().unwrap();
    let (runtime, held) = opening_runtime(&directory);
    let list = StartupNoteList::request(&runtime);
    drop(held);
    block_on(async {
        list.0.await.unwrap().unwrap();
        runtime.shutdown().await.unwrap();
    });
}

/// A launch read that a reload supersedes is cancelled, so the reload doesn't queue behind it.
#[test]
fn a_superseded_launch_note_list_is_cancelled() {
    let directory = tempfile::tempdir().unwrap();
    let (runtime, held) = opening_runtime(&directory);
    let list = StartupNoteList::request(&runtime);
    list.1.cancel();
    drop(held);
    block_on(async {
        assert!(matches!(
            list.0.await.unwrap(),
            Err(ServiceError::Cancelled)
        ));
        runtime.shutdown().await.unwrap();
    });
}

/// The launch note list carries the clock and row settings, so a list shown in the first frame
/// is drawn with them instead of the defaults.
#[test]
fn launch_note_list_carries_the_row_settings() {
    block_on(async {
        let (_directory, runtime) = start().await;
        let current =
            settings::decode(&settings::read(&runtime).unwrap().receive().await.unwrap()).unwrap();
        for (key, value) in [
            ("use_24_hour_time", json!(true)),
            ("timezone", json!("Asia/Seoul")),
        ] {
            settings::save(&runtime, key.into(), current[key].clone(), value)
                .unwrap()
                .receive()
                .await
                .unwrap();
        }
        let list = StartupNoteList::request(&runtime);
        list.0.await.unwrap().unwrap();
        let timeline = list.2.await.unwrap();
        assert!(timeline.use_24_hour_time);
        assert_eq!(timeline.timezone, Some(chrono_tz::Asia::Seoul));
        runtime.shutdown().await.unwrap();
    });
}

#[test]
fn recently_opened_notes_persist_and_malformed_storage_reads_as_empty() {
    block_on(async {
        let (_directory, runtime) = start().await;
        let load = || async {
            load_recent(&runtime, None, CancellationToken::new())
                .unwrap()
                .receive()
                .await
                .unwrap()
        };
        assert!(load().await.is_empty());
        let recent = vec![SessionId("b".into()), SessionId("a".into())];
        save_recent(&runtime, None, recent.clone())
            .unwrap()
            .receive()
            .await
            .unwrap();
        assert_eq!(load().await, recent);
        execute(
            &runtime,
            "UPDATE app_settings SET value_json='{oops' WHERE id='gpui_recent_sessions'",
            vec![],
        )
        .await;
        assert!(load().await.is_empty());
        runtime.shutdown().await.unwrap();
    });
}

#[test]
fn malformed_workflow_storage_is_an_error_and_remains_unchanged() {
    block_on(async {
        let (_directory, runtime) = start().await;
        execute(
            &runtime,
            "INSERT INTO app_settings(id,value_json) VALUES ('automation_workflows','{invalid')",
            vec![],
        )
        .await;
        let workflow = Workflow::empty(None, None, "Untitled automation");
        assert!(
            automations::save(&runtime, workflow)
                .unwrap()
                .receive()
                .await
                .is_err()
        );
        let rows = execute(
            &runtime,
            "SELECT value_json FROM app_settings WHERE id='automation_workflows'",
            vec![],
        )
        .await;
        assert_eq!(rows[0]["value_json"], "{invalid");
        runtime.shutdown().await.unwrap();
    });
}

/// Without planner statistics, SQLite read every note to find one session's note body, which
/// held the note list behind a seconds-long note picker load at startup.
#[test]
fn note_picker_finds_each_note_body_through_its_session() {
    block_on(async {
        let (_directory, runtime) = start().await;
        let plan = execute(
            &runtime,
            &format!("EXPLAIN QUERY PLAN {NOTES_QUERY}"),
            vec![json!("viewer")],
        )
        .await;
        assert!(!plan.is_empty());
        assert!(
            !plan.iter().any(|row| row["detail"]
                .as_str()
                .unwrap()
                .contains("idx_session_documents_kind")),
            "{plan:#?}"
        );
        runtime.shutdown().await.unwrap();
    });
}

async fn execute(runtime: &RuntimeHandle, sql: &str, params: Vec<Value>) -> Vec<Value> {
    let sql = sql.to_owned();
    runtime
        .submit(move |services| async move {
            services
                .executor
                .execute(sql, params)
                .await
                .map_err(|error| ServiceError::Failed(error.to_string().into()))
        })
        .unwrap()
        .receive()
        .await
        .unwrap()
}

/// Upcoming's events for a viewer in this machine's timezone.
async fn upcoming_events(runtime: &RuntimeHandle) -> super::timeline::EventWindow {
    super::timeline::load_events(
        runtime,
        CancellationToken::new(),
        chrono::Local::now().date_naive(),
    )
    .unwrap()
    .receive()
    .await
    .unwrap()
}

async fn start() -> (tempfile::TempDir, RuntimeHandle) {
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("workspace.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    (directory, runtime)
}

#[test]
fn timeline_events_skip_ignored_declined_and_noted_events() {
    block_on(async {
        let (_directory, runtime) = start().await;
        execute(
            &runtime,
            "INSERT INTO calendars(id,name,enabled) VALUES ('work','Work',1)",
            vec![],
        )
        .await;
        for (id, tracking, offset, attendance) in [
            ("upcoming", "a", "+1 hours", None),
            ("ignored", "b", "+1 hours", None),
            (
                "declined",
                "c",
                "+1 hours",
                Some(r#"{"self_status":"declined"}"#),
            ),
            ("noted", "d", "+1 hours", None),
            ("next-week", "f", "+7 days", None),
        ] {
            execute(
                &runtime,
                "INSERT INTO events(id,title,calendar_id,tracking_id_event,started_at,ended_at,attendance_json)
                VALUES (?1,?1,'work',?2,strftime('%Y-%m-%dT%H:%M:%SZ','now',?3),
                    strftime('%Y-%m-%dT%H:%M:%SZ','now',?3,'+1 hours'),?4)",
                vec![json!(id), json!(tracking), json!(offset), json!(attendance)],
            )
            .await;
        }
        execute(
            &runtime,
            "INSERT INTO sessions(id,title,event_json) VALUES ('note','Noted',?)",
            vec![json!(r#"{"tracking_id":"d"}"#)],
        )
        .await;
        execute(
            &runtime,
            "INSERT INTO app_settings(id,value_json) VALUES ('ignored_events',?)",
            vec![json!(r#"[{"tracking_id":"b"},"legacy"]"#)],
        )
        .await;
        let window = upcoming_events(&runtime).await;
        let ids = window
            .events
            .iter()
            .map(|event| event.id.as_ref())
            .collect::<Vec<_>>();
        assert_eq!(ids, ["upcoming"]);
        runtime.shutdown().await.unwrap();
    });
}

#[test]
fn timeline_events_carry_their_calendar_colour_and_whether_a_calendar_is_connected() {
    block_on(async {
        let (_directory, runtime) = start().await;
        let load = || upcoming_events(&runtime);
        let empty = load().await;
        assert!(!empty.connected && empty.events.is_empty());
        execute(
            &runtime,
            "INSERT INTO calendars(id,name,enabled,color) VALUES ('off','Off',0,'#111111')",
            vec![],
        )
        .await;
        assert!(
            !load().await.connected,
            "a disabled calendar is not connected"
        );
        execute(
            &runtime,
            "INSERT INTO calendars(id,name,enabled,color) VALUES ('work','Work',1,'#3b82f6')",
            vec![],
        )
        .await;
        let quiet = load().await;
        assert!(quiet.connected && quiet.events.is_empty());
        // Four days ahead is past Upcoming's last day, so that day loads in full at any hour.
        execute(
            &runtime,
            "INSERT INTO events(id,title,calendar_id,started_at,ended_at)
            VALUES ('late','Late','work',strftime('%Y-%m-%dT%H:%M:%SZ','now','+4 days'),
                strftime('%Y-%m-%dT%H:%M:%SZ','now','+4 days','+1 hours'))",
            vec![],
        )
        .await;
        let window = load().await;
        assert!(window.connected);
        assert_eq!(
            window
                .events
                .iter()
                .map(|event| (event.id.as_ref(), event.color.as_ref()))
                .collect::<Vec<_>>(),
            [("late", "#3b82f6")]
        );
        runtime.shutdown().await.unwrap();
    });
}

#[test]
fn note_folder_resolution_follows_moved_and_locked_notes_and_rejects_deleted_notes() {
    block_on(async {
        let (directory, runtime) = start().await;
        let session = runtime
            .create_note("Folder reveal".into())
            .unwrap()
            .receive()
            .await
            .unwrap()
            .summary
            .id;
        let path = directory
            .path()
            .join("vault/sessions/Research")
            .join(session.0.as_ref());
        std::fs::create_dir_all(&path).unwrap();
        assert_eq!(
            notes::directory(&runtime, session.clone())
                .unwrap()
                .receive()
                .await
                .unwrap()
                .canonicalize()
                .unwrap(),
            // Compare the same file despite macOS symlinks or Windows extended-length paths.
            path.canonicalize().unwrap()
        );
        execute(
            &runtime,
            "UPDATE sessions SET locked=1 WHERE id=?",
            vec![json!(session)],
        )
        .await;
        // Locked notes authenticate in the UI before they are shown in Finder, like shipping.
        assert!(
            notes::directory(&runtime, session.clone())
                .unwrap()
                .receive()
                .await
                .is_ok()
        );
        execute(
            &runtime,
            "UPDATE sessions SET locked=0,deleted_at='deleted' WHERE id=?",
            vec![json!(session)],
        )
        .await;
        assert!(
            notes::directory(&runtime, session)
                .unwrap()
                .receive()
                .await
                .is_err()
        );
        assert!(path.is_dir());
        runtime.shutdown().await.unwrap();
    });
}

#[test]
fn note_folder_resolution_rejects_missing_directories_and_regular_files() {
    block_on(async {
        let (directory, runtime) = start().await;
        let session = runtime
            .create_note("Missing folder".into())
            .unwrap()
            .receive()
            .await
            .unwrap()
            .summary
            .id;
        let path = directory
            .path()
            .join("vault/sessions")
            .join(session.0.as_ref());
        let error = notes::directory(&runtime, session.clone())
            .unwrap()
            .receive()
            .await
            .unwrap_err();
        assert!(error.to_string().contains("Note folder is unavailable"));
        assert!(!path.exists());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "not a directory").unwrap();
        let error = notes::directory(&runtime, session)
            .unwrap()
            .receive()
            .await
            .unwrap_err();
        assert!(error.to_string().contains("not a directory"));
        assert_eq!(std::fs::read_to_string(path).unwrap(), "not a directory");
        runtime.shutdown().await.unwrap();
    });
}

#[test]
fn folder_material_commands_copy_checksum_and_soft_delete_the_catalog_entry() {
    block_on(async {
        let (directory, runtime) = start().await;
        folders::create(&runtime, "Research".into())
            .unwrap()
            .receive()
            .await
            .unwrap();
        let path = directory.path().join("syllabus.txt");
        std::fs::write(&path, "日本 syllabus").unwrap();
        super::folders::material_command(
            &runtime,
            "Research".into(),
            super::folders::MaterialCommand::Import(path),
        )
        .unwrap()
        .receive()
        .await
        .unwrap();
        let materials = super::folders::materials(&runtime, "Research".into())
            .unwrap()
            .receive()
            .await
            .unwrap();
        assert_eq!(materials.len(), 1);
        let rows = execute(&runtime, "SELECT * FROM folder_attachments", vec![]).await;
        assert_eq!(rows[0]["sha256"].as_str().unwrap().len(), 64);
        assert_eq!(rows[0]["relative_path"], "materials/syllabus.txt");
        assert_eq!(
            std::fs::read_to_string(
                directory
                    .path()
                    .join("vault/sessions/Research/materials/syllabus.txt")
            )
            .unwrap(),
            "日本 syllabus"
        );
        super::folders::material_command(
            &runtime,
            "Research".into(),
            super::folders::MaterialCommand::Remove(materials[0].id.clone()),
        )
        .unwrap()
        .receive()
        .await
        .unwrap();
        assert!(
            super::folders::materials(&runtime, "Research".into())
                .unwrap()
                .receive()
                .await
                .unwrap()
                .is_empty()
        );
        runtime.shutdown().await.unwrap();
    });
}

/// Accepts the next connection on a nonblocking `listener` as a blocking stream, failing naming
/// `what` if none arrives.
fn accept_within(listener: &TcpListener, what: &str) -> TcpStream {
    let mut accepted = None;
    crate::test_support::block_until(what, || match listener.accept() {
        Ok((stream, _)) => {
            accepted = Some(stream);
            true
        }
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => false,
        Err(error) => panic!("{error}"),
    });
    let stream = accepted.unwrap();
    // Windows accepts inherit the listener's nonblocking mode.
    stream.set_nonblocking(false).unwrap();
    stream
}

fn provider_fixture(
    responses: Vec<(&'static str, u16, Value)>,
) -> (String, std::thread::JoinHandle<Vec<Value>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    let worker = std::thread::spawn(move || {
        let mut bodies = Vec::new();
        for (expected, status, response) in responses {
            let mut stream = accept_within(&listener, &format!("a request for {expected}"));
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut bytes = Vec::new();
            let mut buffer = [0; 4096];
            let body = loop {
                let size = stream.read(&mut buffer).unwrap();
                assert!(size > 0);
                bytes.extend_from_slice(&buffer[..size]);
                assert!(bytes.len() < 1024 * 1024);
                if let Some(end) = bytes.windows(4).position(|bytes| bytes == b"\r\n\r\n") {
                    let header = std::str::from_utf8(&bytes[..end]).unwrap();
                    assert!(header.lines().next().unwrap().contains(expected));
                    assert!(
                        header
                            .to_ascii_lowercase()
                            .contains("authorization: bearer fixture-token")
                    );
                    let size = header
                        .lines()
                        .find_map(|line| {
                            line.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|value| value.trim().parse::<usize>().unwrap())
                        })
                        .unwrap_or(0);
                    if bytes.len() >= end + 4 + size {
                        break if size == 0 {
                            Value::Null
                        } else {
                            serde_json::from_slice(&bytes[end + 4..end + 4 + size]).unwrap()
                        };
                    }
                }
            };
            bodies.push(body);
            let encoded = response.to_string();
            write!(stream,"HTTP/1.1 {status} Fixture\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{encoded}",encoded.len()).unwrap();
        }
        bodies
    });
    (address, worker)
}

#[test]
fn automation_provider_adapters_follow_openapi_and_durable_errors_never_claim_success() {
    block_on(async {
        let (_directory, runtime) = start().await;
        let session = runtime
            .create_note("Provider contract".into())
            .unwrap()
            .receive()
            .await
            .unwrap()
            .summary
            .id;
        execute(&runtime,"INSERT INTO session_documents(id,session_id,kind,body_format,body) VALUES ('summary',?,'summary','markdown','Summary text')",vec![json!(session.0)]).await;
        execute(
            &runtime,
            "INSERT INTO action_items(id,session_id,text) VALUES ('action',?,'Follow up')",
            vec![json!(session.0)],
        )
        .await;
        let connections = json!({"connections":[{"integration_id":"notion","connection_id":"notion-connection","status":"connected"},{"integration_id":"linear","connection_id":"linear-connection","status":"connected"}]});
        let (address, worker) = provider_fixture(vec![
            ("/messenger/slack/messages", 200, json!({"ok":true})),
            ("/nango/connections", 200, connections.clone()),
            ("/notion/append-update", 200, json!({})),
            ("/nango/connections", 200, connections),
            ("/ticket/linear/create-issue", 200, json!({"id":"issue"})),
        ]);
        let target = |kind, id: &str, name: &str| Step::Target {
            id: id.into(),
            kind,
            target: Some(Target {
                id: id.into(),
                name: name.into(),
            }),
        };
        let mut workflow = Workflow::empty(None, None, "Provider contract");
        workflow.enabled = true;
        workflow.steps = vec![
            target(StepType::Slack, "channel", "Channel"),
            target(StepType::Notion, "page", "Page"),
            target(StepType::Linear, "team", "Team"),
        ];
        let id = workflow.id.clone();
        automations::save(&runtime, workflow)
            .unwrap()
            .receive()
            .await
            .unwrap();
        let client = super::automation_runner::AutomationClient::new(
            &address,
            "fixture-token".into(),
            "Fixture".into(),
        )
        .unwrap();
        super::automation_runner::run(&runtime, id.clone(), session.clone(), Some(client))
            .unwrap()
            .receive()
            .await
            .unwrap();
        let bodies = worker.join().unwrap();
        assert_eq!(bodies[0]["channel"], "channel");
        assert!(bodies[0]["text"].as_str().unwrap().contains("Summary text"));
        assert_eq!(bodies[2]["connection_id"], "notion-connection");
        assert_eq!(bodies[4]["title"], "Follow up");
        let stored = execute(
            &runtime,
            "SELECT value_json FROM app_settings WHERE id='automation_workflows'",
            vec![],
        )
        .await;
        let workflows =
            super::mutations::decode_json_text(stored[0]["value_json"].as_str().unwrap()).unwrap();
        assert_eq!(workflows[0]["lastRun"]["status"], "success");
        super::automation_runner::allow_retry(&runtime, id.clone(), session.clone())
            .unwrap()
            .receive()
            .await
            .unwrap();
        let (address, worker) = provider_fixture(vec![(
            "/messenger/slack/messages",
            503,
            json!({"error":"unavailable"}),
        )]);
        let client = super::automation_runner::AutomationClient::new(
            &address,
            "fixture-token".into(),
            "Fixture".into(),
        )
        .unwrap();
        assert!(
            super::automation_runner::run(&runtime, id, session.clone(), Some(client))
                .unwrap()
                .receive()
                .await
                .is_err()
        );
        worker.join().unwrap();
        let stored = execute(
            &runtime,
            "SELECT value_json FROM app_settings WHERE id='automation_workflows'",
            vec![],
        )
        .await;
        let workflows =
            super::mutations::decode_json_text(stored[0]["value_json"].as_str().unwrap()).unwrap();
        assert_eq!(workflows[0]["lastRun"]["status"], "error");
        assert!(super::automations::already_processed(
            &workflows[0],
            &session.0
        ));
        runtime.shutdown().await.unwrap();
    });
}

async fn note_with_summary(runtime: &RuntimeHandle) -> SessionId {
    let session = runtime
        .create_note("Weekly sync".into())
        .unwrap()
        .receive()
        .await
        .unwrap()
        .summary
        .id;
    execute(runtime,"INSERT INTO session_documents(id,session_id,kind,body_format,body) VALUES ('summary',?,'summary','markdown','Summary text')",vec![json!(session.0)]).await;
    session
}

#[test]
fn a_slow_automation_destination_does_not_hold_the_database_queue() {
    block_on(async {
        let (_directory, runtime) = start().await;
        let session = note_with_summary(&runtime).await;
        let mut workflow = Workflow::empty(None, None, "Recap");
        workflow.enabled = true;
        workflow.steps = vec![Step::Target {
            id: "channel".into(),
            kind: StepType::Slack,
            target: Some(Target {
                id: "channel".into(),
                name: "Channel".into(),
            }),
        }];
        let id = workflow.id.clone();
        automations::save(&runtime, workflow)
            .unwrap()
            .receive()
            .await
            .unwrap();
        // A destination that accepts the request and never answers.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let client = super::automation_runner::AutomationClient::new(
            &address,
            "fixture-token".into(),
            "Fixture".into(),
        )
        .unwrap();
        let run = super::automation_runner::run(&runtime, id, session, Some(client)).unwrap();
        let stream = accept_within(&listener, "the automation request");
        // Note opens and saves queue behind this barrier; it must not wait for the request.
        let barrier = runtime.flush().unwrap();
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || sender.send(block_on(barrier.receive())));
        assert!(matches!(
            receiver.recv_timeout(Duration::from_secs(5)),
            Ok(Ok(()))
        ));
        drop(stream);
        assert!(run.receive().await.is_err());
        runtime.shutdown().await.unwrap();
    });
}

/// Quitting closed the database queue before an accepted run finished, so a Slack request that
/// completed during the drain could not record itself and the workflow stayed "running".
#[test]
fn an_automation_that_finishes_while_quitting_records_its_run() {
    block_on(async {
        let (directory, runtime) = start().await;
        let session = note_with_summary(&runtime).await;
        let mut workflow = Workflow::empty(None, None, "Recap");
        workflow.enabled = true;
        workflow.steps = vec![Step::Target {
            id: "channel".into(),
            kind: StepType::Slack,
            target: Some(Target {
                id: "channel".into(),
                name: "Channel".into(),
            }),
        }];
        let id = workflow.id.clone();
        automations::save(&runtime, workflow)
            .unwrap()
            .receive()
            .await
            .unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let client = super::automation_runner::AutomationClient::new(
            &format!("http://{}", listener.local_addr().unwrap()),
            "fixture-token".into(),
            "Fixture".into(),
        )
        .unwrap();
        listener.set_nonblocking(true).unwrap();
        let run = super::automation_runner::run(&runtime, id, session, Some(client)).unwrap();
        let mut stream = accept_within(&listener, "the automation request");
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        // Read the whole request, so answering it cannot reset the connection.
        let mut request = Vec::new();
        let mut buffer = [0; 4096];
        loop {
            let size = stream.read(&mut buffer).unwrap();
            assert!(size > 0);
            request.extend_from_slice(&buffer[..size]);
            let Some(end) = request.windows(4).position(|bytes| bytes == b"\r\n\r\n") else {
                continue;
            };
            let length = std::str::from_utf8(&request[..end])
                .unwrap()
                .lines()
                .find_map(|line| {
                    line.to_ascii_lowercase()
                        .strip_prefix("content-length:")
                        .map(|value| value.trim().parse::<usize>().unwrap())
                })
                .unwrap_or(0);
            if request.len() >= end + 4 + length {
                break;
            }
        }
        // The destination answers only once quitting has begun.
        let quitting = {
            let runtime = runtime.clone();
            std::thread::spawn(move || block_on(runtime.shutdown()))
        };
        let mut state = runtime.state();
        while !matches!(
            *state.borrow_and_update(),
            desktop_runtime::RuntimeState::Draining
        ) {
            state.changed().await.unwrap();
        }
        write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{{\"ok\":true}}").unwrap();
        assert_eq!(run.receive().await.unwrap(), "#Channel");
        quitting.join().unwrap().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("workspace.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        let stored = execute(
            &runtime,
            "SELECT value_json FROM app_settings WHERE id='automation_workflows'",
            vec![],
        )
        .await;
        let workflows =
            super::mutations::decode_json_text(stored[0]["value_json"].as_str().unwrap()).unwrap();
        assert_eq!(workflows[0]["lastRun"]["status"], "success");
        runtime.shutdown().await.unwrap();
    });
}

#[test]
fn an_automation_crossing_shutdown_grace_records_error_and_preserves_replay_guard() {
    block_on(async {
        let (directory, runtime) = start().await;
        let session = note_with_summary(&runtime).await;
        let mut workflow = Workflow::empty(None, None, "Recap");
        workflow.enabled = true;
        workflow.steps = vec![Step::Target {
            id: "channel".into(),
            kind: StepType::Slack,
            target: Some(Target {
                id: "channel".into(),
                name: "Channel".into(),
            }),
        }];
        let id = workflow.id.clone();
        automations::save(&runtime, workflow)
            .unwrap()
            .receive()
            .await
            .unwrap();
        // A destination that accepts the full request and never answers past shutdown grace.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let client = super::automation_runner::AutomationClient::new(
            &format!("http://{}", listener.local_addr().unwrap()),
            "fixture-token".into(),
            "Fixture".into(),
        )
        .unwrap();
        listener.set_nonblocking(true).unwrap();
        let run =
            super::automation_runner::run(&runtime, id.clone(), session.clone(), Some(client))
                .unwrap();
        let mut stream = accept_within(&listener, "the automation request");
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut request = Vec::new();
        let mut buffer = [0; 4096];
        loop {
            let size = stream.read(&mut buffer).unwrap();
            assert!(size > 0);
            request.extend_from_slice(&buffer[..size]);
            let Some(end) = request.windows(4).position(|bytes| bytes == b"\r\n\r\n") else {
                continue;
            };
            let length = std::str::from_utf8(&request[..end])
                .unwrap()
                .lines()
                .find_map(|line| {
                    line.to_ascii_lowercase()
                        .strip_prefix("content-length:")
                        .map(|value| value.trim().parse::<usize>().unwrap())
                })
                .unwrap_or(0);
            if request.len() >= end + 4 + length {
                break;
            }
        }

        // Shutdown crosses the service grace cutoff while the destination still has not answered;
        // the runner must cancel the request and record a terminal error instead of stranding
        // the workflow in "running".
        let quitting = {
            let runtime = runtime.clone();
            std::thread::spawn(move || block_on(runtime.shutdown()))
        };
        assert!(run.receive().await.is_err());
        quitting
            .join()
            .unwrap()
            .expect("cooperative automation cutoff should complete shutdown without forced abort");
        drop(stream);

        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("workspace.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        let stored = execute(
            &runtime,
            "SELECT value_json FROM app_settings WHERE id='automation_workflows'",
            vec![],
        )
        .await;
        let workflows =
            super::mutations::decode_json_text(stored[0]["value_json"].as_str().unwrap()).unwrap();
        assert_eq!(workflows[0]["lastRun"]["status"], "error");
        assert!(
            workflows[0]["processedSessionIds"]
                .as_array()
                .is_some_and(|ids| ids.iter().any(|entry| entry.as_str() == Some(&session.0))),
            "replay reservation must be preserved when in-flight delivery outcome is uncertain"
        );
        // Replay remains blocked until explicitly cleared with allow_retry.
        let replay =
            super::automation_runner::run(&runtime, id.clone(), session.clone(), None).unwrap();
        assert!(replay.receive().await.is_err());
        super::automation_runner::allow_retry(&runtime, id, session)
            .unwrap()
            .receive()
            .await
            .unwrap();
        runtime.shutdown().await.unwrap();
    });
}

#[test]
fn a_signed_out_starter_run_leaves_the_note_for_a_later_delivery() {
    block_on(async {
        let (_directory, runtime) = start().await;
        let session = note_with_summary(&runtime).await;
        execute(
            &runtime,
            "INSERT INTO app_settings(id,value_json) VALUES ('automation_slack_recap_enabled','true'),('automation_slack_recap_channel',?)",
            vec![json!(json!(r#"{"id":"C1","name":"eng"}"#).to_string())],
        )
        .await;
        let run = |client| {
            super::automation_runner::run_starters(
                &runtime,
                super::automation_runner::Trigger::NoteEnhanced,
                session.clone(),
                client,
            )
            .unwrap()
            .receive()
        };
        let messages = run(None).await.unwrap();
        assert!(
            messages.len() == 1 && messages[0].contains("Sign in"),
            "{messages:?}"
        );
        let (address, worker) = provider_fixture(vec![(
            "/messenger/slack/messages",
            200,
            json!({"ok": true}),
        )]);
        let client = super::automation_runner::AutomationClient::new(
            &address,
            "fixture-token".into(),
            "Fixture".into(),
        )
        .unwrap();
        assert_eq!(run(Some(client)).await.unwrap(), ["#eng"]);
        assert_eq!(worker.join().unwrap()[0]["channel"], "C1");
        // Delivered once, so a later run skips the note.
        assert!(run(None).await.unwrap().is_empty());
        runtime.shutdown().await.unwrap();
    });
}

#[test]
fn a_starter_cancelled_during_reservation_stays_retryable_after_relaunch() {
    block_on(async {
        let (directory, runtime) = start().await;
        let session = note_with_summary(&runtime).await;
        execute(
            &runtime,
            "INSERT INTO app_settings(id,value_json) VALUES ('automation_notion_update_enabled','true'),('automation_notion_update_page',?),('automation_notion_update_processed',?)",
            vec![
                json!(json!(r#"{"id":"P1","name":"Weekly"}"#).to_string()),
                json!(json!(r#"["earlier-session"]"#).to_string()),
            ],
        )
        .await;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let server_address = listener.local_addr().unwrap();
        let address = format!("http://{server_address}");
        let stop_server = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_flag = stop_server.clone();
        let unexpected_requests = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let unexpected_count = unexpected_requests.clone();
        let server = std::thread::spawn(move || {
            let mut stream = accept_within(&listener, "the starter request");
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut bytes = Vec::new();
            let mut buffer = [0; 4096];
            loop {
                let size = stream.read(&mut buffer).unwrap();
                assert!(size > 0);
                bytes.extend_from_slice(&buffer[..size]);
                if bytes.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            let header = std::str::from_utf8(&bytes).unwrap();
            assert!(
                header
                    .lines()
                    .next()
                    .unwrap()
                    .contains("/nango/connections")
            );
            let body = json!({
                "connections": [{
                    "integration_id": "notion",
                    "connection_id": "conn-1",
                    "status": "active"
                }]
            })
            .to_string();
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
            drop(stream);
            listener.set_nonblocking(false).unwrap();
            for stream in listener.incoming() {
                if stop_flag.load(std::sync::atomic::Ordering::SeqCst) {
                    break;
                }
                stream.unwrap();
                unexpected_count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        });

        let (reserved_rx, continue_tx, _reserve_guard) =
            super::automation_runner::pause_after_reserve_for_test(session.clone());
        let client = super::automation_runner::AutomationClient::new(
            &address,
            "fixture-token".into(),
            "Fixture".into(),
        )
        .unwrap();
        let starters = super::automation_runner::run_starters(
            &runtime,
            super::automation_runner::Trigger::NoteEnhanced,
            session.clone(),
            Some(client),
        )
        .unwrap();
        // Wait deterministically until `reserve_starter` has actually committed the reservation
        // before triggering shutdown so rollback is always exercised.
        reserved_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let reserved = execute(
            &runtime,
            "SELECT value_json FROM app_settings WHERE id='automation_notion_update_processed'",
            vec![],
        )
        .await;
        let reserved_processed =
            super::mutations::decode_json_text(reserved[0]["value_json"].as_str().unwrap())
                .unwrap();
        let reserved_ids: Vec<&str> = reserved_processed
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert_eq!(
            reserved_ids,
            vec!["earlier-session", session.0.as_ref()],
            "reserve_starter must commit the pending session before shutdown cancels"
        );

        let mut runtime_state = runtime.state();
        let quitting = {
            let runtime = runtime.clone();
            std::thread::spawn(move || block_on(runtime.shutdown()))
        };
        while matches!(
            *runtime_state.borrow_and_update(),
            desktop_runtime::RuntimeState::Ready
        ) {
            runtime_state.changed().await.unwrap();
        }
        continue_tx.send(()).unwrap();
        let messages = starters.receive().await.unwrap();
        assert_eq!(messages, ["Anarlog quit before this step"]);
        quitting.join().unwrap().unwrap();
        // The accept blocks until a connection arrives, so connect once to let it see the stop.
        stop_server.store(true, std::sync::atomic::Ordering::SeqCst);
        TcpStream::connect(server_address).expect("wake the fixture listener");
        server.join().unwrap();
        assert_eq!(
            unexpected_requests.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "cancelled starter must not dispatch a destination request"
        );

        // Relaunching on the same database must allow the unsent starter to deliver the note
        // while preserving earlier delivered session IDs.
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("workspace.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        let stored = execute(
            &runtime,
            "SELECT value_json FROM app_settings WHERE id='automation_notion_update_processed'",
            vec![],
        )
        .await;
        let processed =
            super::mutations::decode_json_text(stored[0]["value_json"].as_str().unwrap()).unwrap();
        let ids: Vec<&str> = processed
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert_eq!(
            ids,
            vec!["earlier-session"],
            "cancelled starter reservation must be released without dropping prior sessions"
        );

        let (retry_address, worker) = provider_fixture(vec![
            (
                "/nango/connections",
                200,
                json!({
                    "connections": [{
                        "integration_id": "notion",
                        "connection_id": "conn-1",
                        "status": "active"
                    }]
                }),
            ),
            ("/notion/append-update", 200, json!({"ok": true})),
        ]);
        let retry_client = super::automation_runner::AutomationClient::new(
            &retry_address,
            "fixture-token".into(),
            "Fixture".into(),
        )
        .unwrap();
        let retried = super::automation_runner::run_starters(
            &runtime,
            super::automation_runner::Trigger::NoteEnhanced,
            session,
            Some(retry_client),
        )
        .unwrap()
        .receive()
        .await
        .unwrap();
        assert_eq!(retried, ["Weekly"]);
        let bodies = worker.join().unwrap();
        assert_eq!(bodies[1]["page_id"], "P1");
        runtime.shutdown().await.unwrap();
    });
}

#[test]
fn crm_update_starter_logs_summary_and_handles_missing_and_reconnect_errors() {
    block_on(async {
        let (_directory, runtime) = start().await;
        let session = note_with_summary(&runtime).await;
        execute(
            &runtime,
            "INSERT INTO action_items(id,session_id,text) VALUES ('act-1',?,'Send MSA')",
            vec![json!(session.0)],
        )
        .await;
        execute(
            &runtime,
            "INSERT INTO humans(id,name) VALUES ('h1','Ada Lovelace'),('h2','Bob Unknown')",
            vec![],
        )
        .await;
        execute(
            &runtime,
            "INSERT INTO session_participants(id,session_id,human_id,display_name,email,source) VALUES
                ('sp1',?,'h1','Ada Lovelace','ada@acme.com','auto'),
                ('sp2',?,'h2','Bob Unknown','bob@unknown.com','auto')",
            vec![json!(session.0), json!(session.0)],
        )
        .await;
        execute(
            &runtime,
            "INSERT INTO app_settings(id,value_json) VALUES
                ('automation_crm_update_enabled','true'),
                ('automation_crm_update_target',?)",
            vec![json!(
                json!(r#"{"id":"hubspot","name":"HubSpot"}"#).to_string()
            )],
        )
        .await;

        let connections = json!({
            "connections": [{"integration_id": "hubspot", "connection_id": "hs-conn-1", "status": "connected"}]
        });
        let (address, worker) = provider_fixture(vec![
            ("/nango/connections", 200, connections.clone()),
            (
                "/crm/log-note",
                200,
                json!({"contactId": "c-101", "noteId": "n-1"}),
            ),
            (
                "/crm/log-note",
                404,
                json!({"error": {"code": "contact_not_found"}}),
            ),
        ]);
        let client = super::automation_runner::AutomationClient::new(
            &address,
            "fixture-token".into(),
            "me@anarlog.com".into(),
        )
        .unwrap();
        let messages = super::automation_runner::run_starters(
            &runtime,
            super::automation_runner::Trigger::NoteEnhanced,
            session.clone(),
            Some(client),
        )
        .unwrap()
        .receive()
        .await
        .unwrap();
        assert_eq!(messages, ["Logged note in HubSpot"]);
        let bodies = worker.join().unwrap();
        assert_eq!(bodies[1]["provider"], "hubspot");
        assert_eq!(bodies[1]["email"], "ada@acme.com");
        let note_body = bodies[1]["body"].as_str().unwrap();
        assert!(note_body.contains("Summary text"));
        assert!(note_body.contains("Send MSA"));

        let last_run = execute(
            &runtime,
            "SELECT value_json FROM app_settings WHERE id='automation_crm_update_last_run'",
            vec![],
        )
        .await;
        assert!(
            last_run[0]["value_json"]
                .as_str()
                .unwrap()
                .contains("success")
        );

        // 424 reconnect_required surfaces an actionable reconnect error.
        let session2 = runtime
            .create_note("Follow-up sync".into())
            .unwrap()
            .receive()
            .await
            .unwrap()
            .summary
            .id;
        execute(
            &runtime,
            "INSERT INTO session_documents(id,session_id,kind,body_format,body) VALUES ('summary-2',?,'summary','markdown','Summary text')",
            vec![json!(session2.0)],
        )
        .await;
        execute(
            &runtime,
            "INSERT INTO session_participants(id,session_id,human_id,display_name,email,source) VALUES
                ('sp3',?,'h1','Ada Lovelace','ada@acme.com','auto')",
            vec![json!(session2.0)],
        )
        .await;
        let (address, worker) = provider_fixture(vec![
            ("/nango/connections", 200, connections.clone()),
            (
                "/crm/log-note",
                424,
                json!({"error": {"code": "reconnect_required"}}),
            ),
        ]);
        let client = super::automation_runner::AutomationClient::new(
            &address,
            "fixture-token".into(),
            "me@anarlog.com".into(),
        )
        .unwrap();
        let messages = super::automation_runner::run_starters(
            &runtime,
            super::automation_runner::Trigger::NoteEnhanced,
            session2.clone(),
            Some(client),
        )
        .unwrap()
        .receive()
        .await
        .unwrap();
        worker.join().unwrap();
        assert!(messages[0].contains("Reconnect HubSpot"), "{messages:?}");

        // Because 424 happened before any attendee write succeeded, the reservation is released
        // and re-running after reconnect succeeds.
        let (address, worker) = provider_fixture(vec![
            ("/nango/connections", 200, connections.clone()),
            (
                "/crm/log-note",
                200,
                json!({"contactId": "c-101", "noteId": "n-2"}),
            ),
        ]);
        let client = super::automation_runner::AutomationClient::new(
            &address,
            "fixture-token".into(),
            "me@anarlog.com".into(),
        )
        .unwrap();
        let retried = super::automation_runner::run_starters(
            &runtime,
            super::automation_runner::Trigger::NoteEnhanced,
            session2,
            Some(client),
        )
        .unwrap()
        .receive()
        .await
        .unwrap();
        worker.join().unwrap();
        assert_eq!(retried, ["Logged note in HubSpot"]);

        // If an earlier attendee write succeeded before a 424 error, duplicate protection stays set
        // so retrying does not duplicate the already-logged contact note.
        let session3 = runtime
            .create_note("Partial sync".into())
            .unwrap()
            .receive()
            .await
            .unwrap()
            .summary
            .id;
        execute(
            &runtime,
            "INSERT INTO session_documents(id,session_id,kind,body_format,body) VALUES ('summary-3',?,'summary','markdown','Summary text')",
            vec![json!(session3.0)],
        )
        .await;
        execute(
            &runtime,
            "INSERT INTO session_participants(id,session_id,human_id,display_name,email,source) VALUES
                ('sp4',?,'h1','Ada Lovelace','ada@acme.com','auto'),
                ('sp5',?,'h2','Bob Unknown','bob@unknown.com','auto')",
            vec![json!(session3.0), json!(session3.0)],
        )
        .await;
        let (address, worker) = provider_fixture(vec![
            ("/nango/connections", 200, connections.clone()),
            (
                "/crm/log-note",
                200,
                json!({"contactId": "c-101", "noteId": "n-3"}),
            ),
            (
                "/crm/log-note",
                424,
                json!({"error": {"code": "reconnect_required"}}),
            ),
        ]);
        let client = super::automation_runner::AutomationClient::new(
            &address,
            "fixture-token".into(),
            "me@anarlog.com".into(),
        )
        .unwrap();
        let partial_messages = super::automation_runner::run_starters(
            &runtime,
            super::automation_runner::Trigger::NoteEnhanced,
            session3.clone(),
            Some(client),
        )
        .unwrap()
        .receive()
        .await
        .unwrap();
        worker.join().unwrap();
        assert!(
            partial_messages[0].contains("Reconnect HubSpot"),
            "{partial_messages:?}"
        );
        let duplicate_attempt = super::automation_runner::run_starters(
            &runtime,
            super::automation_runner::Trigger::NoteEnhanced,
            session3,
            None,
        )
        .unwrap()
        .receive()
        .await
        .unwrap();
        assert!(duplicate_attempt.is_empty(), "{duplicate_attempt:?}");

        // Non-contact_not_found HTTP 404 responses surface an error instead of silently skipping.
        let session4 = runtime
            .create_note("Route 404 sync".into())
            .unwrap()
            .receive()
            .await
            .unwrap()
            .summary
            .id;
        execute(
            &runtime,
            "INSERT INTO session_documents(id,session_id,kind,body_format,body) VALUES ('summary-4',?,'summary','markdown','Summary text')",
            vec![json!(session4.0)],
        )
        .await;
        execute(
            &runtime,
            "INSERT INTO session_participants(id,session_id,human_id,display_name,email,source) VALUES
                ('sp6',?,'h1','Ada Lovelace','ada@acme.com','auto')",
            vec![json!(session4.0)],
        )
        .await;
        let (address, worker) = provider_fixture(vec![
            ("/nango/connections", 200, connections),
            (
                "/crm/log-note",
                404,
                json!({"error": {"code": "not_connected", "message": "Integration route missing"}}),
            ),
        ]);
        let client = super::automation_runner::AutomationClient::new(
            &address,
            "fixture-token".into(),
            "me@anarlog.com".into(),
        )
        .unwrap();
        let route_404_messages = super::automation_runner::run_starters(
            &runtime,
            super::automation_runner::Trigger::NoteEnhanced,
            session4,
            Some(client),
        )
        .unwrap()
        .receive()
        .await
        .unwrap();
        worker.join().unwrap();
        assert!(
            route_404_messages[0].contains("HTTP 404"),
            "{route_404_messages:?}"
        );
        runtime.shutdown().await.unwrap();
    });
}

#[test]
fn pre_meeting_brief_automation_writes_empty_memo_from_crm_and_skips_nonempty_memos() {
    use crate::meeting::ai::{AiServices, ProviderAdapter, ProviderEvent, Request};
    use futures::StreamExt as _;

    struct BriefFakeProvider;
    impl ProviderAdapter for BriefFakeProvider {
        fn stream(
            &self,
            _request: Request,
        ) -> futures::future::BoxFuture<
            'static,
            desktop_runtime::Result<
                futures::stream::BoxStream<'static, desktop_runtime::Result<ProviderEvent>>,
            >,
        > {
            let reply = r#"{"opener":"Review security timeline","bullets":["SOC2 report requested","Pilot closes Friday","Confirm legal owner"]}"#;
            Box::pin(async move {
                Ok(futures::stream::iter(vec![Ok(ProviderEvent::Text(reply.to_owned()))]).boxed())
            })
        }
    }

    block_on(async {
        let (_directory, runtime) = start().await;
        let empty_session = runtime
            .create_note("Acme Discovery".into())
            .unwrap()
            .receive()
            .await
            .unwrap()
            .summary
            .id;
        execute(
            &runtime,
            "INSERT INTO humans(id,name) VALUES ('h1','Ada Lovelace')",
            vec![],
        )
        .await;
        execute(
            &runtime,
            "INSERT INTO session_participants(id,session_id,human_id,display_name,email,source) VALUES
                ('sp1',?,'h1','Ada Lovelace','ada@acme.com','auto')",
            vec![json!(empty_session.0)],
        )
        .await;
        execute(
            &runtime,
            "INSERT INTO app_settings(id,value_json) VALUES
                ('automation_pre_meeting_brief_enabled','true'),
                ('automation_pre_meeting_brief_config',?)",
            vec![json!(
                json!(r#"{"leadMinutes":15,"crmProvider":"hubspot"}"#).to_string()
            )],
        )
        .await;

        let schedule = super::automation_runner::brief_automation_schedule(&runtime)
            .unwrap()
            .receive()
            .await
            .unwrap();
        assert_eq!(schedule.max_lead_minutes, Some(15));

        let ai = Arc::new(
            AiServices::new(
                runtime.clone(),
                Arc::new(|_| {
                    let adapter: Arc<dyn ProviderAdapter> = Arc::new(BriefFakeProvider);
                    Box::pin(async move { Ok(adapter) })
                }),
                Arc::new(|_, _, _| Box::pin(async { Ok(json!({})) })),
                Arc::new(|_| false),
            )
            .unwrap(),
        );
        let (address, worker) = provider_fixture(vec![
            (
                "/nango/connections",
                200,
                json!({"connections":[{"integration_id":"hubspot","connection_id":"hs-1","status":"connected"}]}),
            ),
            (
                "/crm/contact-context",
                200,
                json!({
                    "contact": {"id": "101", "name": "Ada Lovelace", "email": "ada@acme.com", "companyName": "Acme", "jobTitle": "CTO"},
                    "deals": [{"name": "Acme Pilot", "stage": "Security Review", "amount": "24000"}],
                    "notes": [{"title": "Intro", "body": "SOC2 report requested", "createdAt": "2026-11-20T09:00:00Z"}]
                }),
            ),
        ]);
        let client = super::automation_runner::AutomationClient::new(
            &address,
            "fixture-token".into(),
            "me@anarlog.com".into(),
        )
        .unwrap();

        let wrote = super::automation_runner::run_pre_meeting_briefs(
            &runtime,
            ai.clone(),
            empty_session.clone(),
            Some(client),
            10,
        )
        .unwrap()
        .receive()
        .await
        .unwrap();
        assert_eq!(wrote, super::automation_runner::PreMeetingBriefRun::Written);
        let bodies = worker.join().unwrap();
        assert_eq!(bodies[1]["provider"], "hubspot");
        assert_eq!(bodies[1]["email"], "ada@acme.com");

        let opened = runtime
            .open_session(empty_session.clone(), CancellationToken::new())
            .unwrap()
            .receive()
            .await
            .unwrap();
        let saved_note = opened.note.unwrap();
        assert_eq!(saved_note.body_format.as_ref(), "prosemirror_json");
        assert!(saved_note.body.contains("Review security timeline"));

        // Re-running for the same session is deduplicated.
        let rerun = super::automation_runner::run_pre_meeting_briefs(
            &runtime,
            ai.clone(),
            empty_session,
            None,
            10,
        )
        .unwrap()
        .receive()
        .await
        .unwrap();
        assert_eq!(
            rerun,
            super::automation_runner::PreMeetingBriefRun::DoneNoOp
        );

        // Existing user memos — plain text, attachment-only TipTap docs, and non-blank Markdown
        // memos like "123" — are never overwritten.
        for (idx, (title, format, body)) in [
            (
                "Existing Agenda",
                "prosemirror_json",
                r#"{"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"My manual agenda"}]}]}"#,
            ),
            (
                "Attachment Only",
                "prosemirror_json",
                r#"{"type":"doc","content":[{"type":"attachment","attrs":{"id":"att-1","name":"deck.pdf"}}]}"#,
            ),
            ("Numeric Markdown", "markdown", "123"),
        ]
        .into_iter()
        .enumerate()
        {
            let non_empty = runtime
                .create_note(title.into())
                .unwrap()
                .receive()
                .await
                .unwrap();
            let note_doc = non_empty.note.unwrap();
            let sid = non_empty.summary.id;
            execute(
                &runtime,
                "UPDATE session_documents SET body_format = ?, body = ? WHERE id = ?",
                vec![json!(format), json!(body), json!(note_doc.id.0)],
            )
            .await;
            execute(
                &runtime,
                "INSERT INTO session_participants(id,session_id,human_id,display_name,email,source) VALUES
                    (?,?,'h1','Ada Lovelace','ada@acme.com','auto')",
                vec![json!(format!("sp-ne-{idx}")), json!(sid.0)],
            )
            .await;
            let outcome = super::automation_runner::run_pre_meeting_briefs(
                &runtime,
                ai.clone(),
                sid.clone(),
                None,
                10,
            )
            .unwrap()
            .receive()
            .await
            .unwrap();
            assert_eq!(
                outcome,
                super::automation_runner::PreMeetingBriefRun::DoneNoOp,
                "{title}"
            );
            let reopened = runtime
                .open_session(sid, CancellationToken::new())
                .unwrap()
                .receive()
                .await
                .unwrap();
            assert_eq!(reopened.note.unwrap().body.as_ref(), body, "{title}");
        }
        runtime.shutdown().await.unwrap();
    });
}

#[test]
fn scheduled_brief_pipeline_respects_no_orphan_notes_start_deadline_crm_union_and_rapid_edits() {
    use crate::meeting::{
        ai::{AiServices, ProviderAdapter, ProviderEvent, Request},
        schedule::brief_schedule::{BriefMeeting, BriefScheduler, UPCOMING_BRIEF_SQL},
    };
    use futures::StreamExt as _;

    struct BriefFakeProvider;
    impl ProviderAdapter for BriefFakeProvider {
        fn stream(
            &self,
            _request: Request,
        ) -> futures::future::BoxFuture<
            'static,
            desktop_runtime::Result<
                futures::stream::BoxStream<'static, desktop_runtime::Result<ProviderEvent>>,
            >,
        > {
            let reply = r#"{"opener":"Walk through renewal scope","bullets":["HubSpot deal in Procurement","Confirm pricing tier"]}"#;
            Box::pin(async move {
                Ok(futures::stream::iter(vec![Ok(ProviderEvent::Text(reply.to_owned()))]).boxed())
            })
        }
    }

    block_on(async {
        let (_directory, runtime) = start().await;

        // Rapid independent starter updates (lead time + CRM provider) preserve both fields.
        super::automations::starter_command(
            &runtime,
            super::automations::StarterId::PreMeetingBrief,
            super::automations::StarterCommand::SetEnabled(true),
        )
        .unwrap()
        .receive()
        .await
        .unwrap();
        let lead_save = super::automations::starter_command(
            &runtime,
            super::automations::StarterId::PreMeetingBrief,
            super::automations::StarterCommand::SetBriefLead(30),
        )
        .unwrap();
        let crm_save = super::automations::starter_command(
            &runtime,
            super::automations::StarterId::PreMeetingBrief,
            super::automations::StarterCommand::SetBriefCrm(Some("none".into())),
        )
        .unwrap();
        lead_save.receive().await.unwrap();
        crm_save.receive().await.unwrap();

        let saved_config = execute(
            &runtime,
            "SELECT value_json FROM app_settings WHERE id='automation_pre_meeting_brief_config'",
            vec![],
        )
        .await;
        let parsed: serde_json::Value = serde_json::from_str(
            serde_json::from_str::<String>(saved_config[0]["value_json"].as_str().unwrap())
                .unwrap()
                .as_str(),
        )
        .unwrap();
        assert_eq!(parsed["leadMinutes"], 30);
        assert_eq!(parsed["crmProvider"], "none");

        // Add an overlapping shorter-lead custom workflow requiring HubSpot CRM enrichment.
        let workflows = json!([{
            "id": "wf-hubspot-brief",
            "name": "HubSpot Brief",
            "enabled": true,
            "trigger": "before_meeting",
            "steps": [{
                "id": "step-hubspot-brief",
                "type": "pre_meeting_brief",
                "leadMinutes": 15,
                "crmProvider": "hubspot"
            }]
        }]);
        execute(
            &runtime,
            "INSERT OR REPLACE INTO app_settings(id, value_json) VALUES ('automation_workflows', ?)",
            vec![json!(json!(workflows.to_string()).to_string())],
        )
        .await;

        let schedule = super::automation_runner::brief_automation_schedule(&runtime)
            .unwrap()
            .receive()
            .await
            .unwrap();
        assert_eq!(schedule.max_lead_minutes, Some(30));

        let now = chrono::Utc::now();
        let start_25m = (now + chrono::Duration::minutes(25))
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let end_25m = (now + chrono::Duration::minutes(55))
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let started_past =
            (now - chrono::Duration::minutes(5)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let end_past = (now + chrono::Duration::minutes(25))
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);

        execute(
            &runtime,
            "INSERT INTO events(id,title,started_at,ended_at,is_all_day,participants_json) VALUES
                ('ev-empty','No Context Sync',?,?,0,?),
                ('ev-crm','Acme Renewal',?,?,0,?),
                ('ev-started','Already Started',?,?,0,?)",
            vec![
                json!(start_25m),
                json!(end_25m),
                json!(r#"[{"name":"Nobody Known","email":"nobody@nowhere.test"}]"#),
                json!(start_25m),
                json!(end_25m),
                json!(r#"[{"name":"Ada Lovelace","email":"ada@acme.com"}]"#),
                json!(started_past),
                json!(end_past),
                json!(r#"[{"name":"Ada Lovelace","email":"ada@acme.com"}]"#),
            ],
        )
        .await;

        let rows = execute(&runtime, UPCOMING_BRIEF_SQL, vec![]).await;
        let meetings: Vec<BriefMeeting> = rows.iter().map(BriefMeeting::from_row).collect();
        let mut scheduler = BriefScheduler::default();
        scheduler.replace(meetings);
        let due = scheduler.select_due(now.timestamp_millis(), schedule.max_lead_minutes.unwrap());
        let due_ids: Vec<&str> = due.iter().map(|m| m.id.as_ref()).collect();
        assert_eq!(due_ids, ["ev-crm", "ev-empty"]);

        let ai = Arc::new(
            AiServices::new(
                runtime.clone(),
                Arc::new(|_| {
                    let adapter: Arc<dyn ProviderAdapter> = Arc::new(BriefFakeProvider);
                    Box::pin(async move { Ok(adapter) })
                }),
                Arc::new(|_, _, _| Box::pin(async { Ok(json!({})) })),
                Arc::new(|_| false),
            )
            .unwrap(),
        );

        // 1. Event with no past notes and no CRM match creates zero orphan notes.
        let (empty_addr, empty_worker) = provider_fixture(vec![
            (
                "/nango/connections",
                200,
                json!({"connections":[{"integration_id":"hubspot","connection_id":"hs-1","status":"connected"}]}),
            ),
            (
                "/crm/contact-context",
                404,
                json!({"error":{"code":"contact_not_found"}}),
            ),
        ]);
        let empty_client = super::automation_runner::AutomationClient::new(
            &empty_addr,
            "fixture-token".into(),
            "me@anarlog.com".into(),
        )
        .unwrap();
        let empty_outcome = super::automation_runner::run_pre_meeting_briefs_for_event(
            &runtime,
            ai.clone(),
            "ev-empty".into(),
            None,
            Some(empty_client),
            25,
            due.iter()
                .find(|m| m.id.as_ref() == "ev-empty")
                .and_then(|m| m.start_ms()),
            AUTOMATIONS_ONLY,
            CancellationToken::new(),
        )
        .unwrap()
        .receive()
        .await
        .unwrap();
        empty_worker.join().unwrap();
        assert_eq!(
            empty_outcome,
            super::automation_runner::PreMeetingBriefRun::DoneNoOp
        );
        let orphan_sessions = execute(
            &runtime,
            "SELECT id FROM sessions WHERE event_id = 'ev-empty'",
            vec![],
        )
        .await;
        assert!(orphan_sessions.is_empty(), "must not create orphan note");

        // 2. Event whose start deadline has already passed is skipped without creating a note.
        let expired_outcome = super::automation_runner::run_pre_meeting_briefs_for_event(
            &runtime,
            ai.clone(),
            "ev-started".into(),
            None,
            None,
            0,
            Some((now - chrono::Duration::minutes(5)).timestamp_millis()),
            AUTOMATIONS_ONLY,
            CancellationToken::new(),
        )
        .unwrap()
        .receive()
        .await
        .unwrap();
        assert_eq!(
            expired_outcome,
            super::automation_runner::PreMeetingBriefRun::DoneNoOp
        );
        let expired_sessions = execute(
            &runtime,
            "SELECT id FROM sessions WHERE event_id = 'ev-started'",
            vec![],
        )
        .await;
        assert!(expired_sessions.is_empty());

        // 3. Overlapping 30m "none" starter + 15m "hubspot" workflow unions CRM sources at 25m,
        // materializes the session, and persists the CRM-enriched brief.
        let (address, worker) = provider_fixture(vec![
            (
                "/nango/connections",
                200,
                json!({"connections":[{"integration_id":"hubspot","connection_id":"hs-1","status":"connected"}]}),
            ),
            (
                "/crm/contact-context",
                200,
                json!({
                    "contact": {"id": "101", "name": "Ada Lovelace", "email": "ada@acme.com", "companyName": "Acme"},
                    "deals": [{"name": "Acme Renewal", "stage": "Procurement"}],
                    "notes": []
                }),
            ),
        ]);
        let client = super::automation_runner::AutomationClient::new(
            &address,
            "fixture-token".into(),
            "me@anarlog.com".into(),
        )
        .unwrap();
        let crm_meeting = due.iter().find(|m| m.id.as_ref() == "ev-crm").unwrap();
        let written = super::automation_runner::run_pre_meeting_briefs_for_event(
            &runtime,
            ai,
            crm_meeting.id.clone(),
            None,
            Some(client),
            25,
            crm_meeting.start_ms(),
            AUTOMATIONS_ONLY,
            CancellationToken::new(),
        )
        .unwrap()
        .receive()
        .await
        .unwrap();
        assert_eq!(
            written,
            super::automation_runner::PreMeetingBriefRun::Written
        );
        let bodies = worker.join().unwrap();
        assert_eq!(bodies[1]["provider"], "hubspot");
        assert_eq!(bodies[1]["email"], "ada@acme.com");

        let created = execute(
            &runtime,
            "SELECT s.id, d.body FROM sessions s JOIN session_documents d ON d.session_id = s.id
             WHERE s.event_id = 'ev-crm' AND d.kind = 'note'",
            vec![],
        )
        .await;
        assert_eq!(created.len(), 1);
        assert!(
            created[0]["body"]
                .as_str()
                .unwrap()
                .contains("Walk through renewal scope")
        );

        runtime.shutdown().await.unwrap();
    });
}

#[test]
fn scheduled_brief_isolates_shared_provider_event_ids_across_calendars_and_prefers_direct_link() {
    use crate::meeting::ai::{AiServices, ProviderAdapter, ProviderEvent, Request};
    use futures::StreamExt as _;

    struct BriefFakeProvider;
    impl ProviderAdapter for BriefFakeProvider {
        fn stream(
            &self,
            _request: Request,
        ) -> futures::future::BoxFuture<
            'static,
            desktop_runtime::Result<
                futures::stream::BoxStream<'static, desktop_runtime::Result<ProviderEvent>>,
            >,
        > {
            let reply = r#"{"opener":"Prepared calendar-scoped brief","bullets":["Point one"]}"#;
            Box::pin(async move {
                Ok(futures::stream::iter(vec![Ok(ProviderEvent::Text(reply.to_owned()))]).boxed())
            })
        }
    }

    block_on(async {
        let (_directory, runtime) = start().await;
        execute(
            &runtime,
            "INSERT INTO app_settings(id,value_json) VALUES
                ('automation_pre_meeting_brief_enabled','true'),
                ('automation_pre_meeting_brief_config',?)",
            vec![json!(
                json!(r#"{"leadMinutes":30,"crmProvider":"none"}"#).to_string()
            )],
        )
        .await;

        let now = chrono::Utc::now();
        let start_10m = (now + chrono::Duration::minutes(10))
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let end_10m = (now + chrono::Duration::minutes(40))
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let start_ms = Some(
            chrono::DateTime::parse_from_rfc3339(&start_10m)
                .unwrap()
                .timestamp_millis(),
        );

        // Past meeting note with Ada so both upcoming meetings have local brief context.
        execute(
            &runtime,
            "INSERT INTO humans(id,name,email) VALUES ('h-ada','Ada Lovelace','ada@acme.com')",
            vec![],
        )
        .await;
        execute(
            &runtime,
            "INSERT INTO sessions(id,title,started_at,created_at) VALUES ('sess-past','Past Sync','2026-10-01T10:00:00Z','2026-10-01T10:00:00Z')",
            vec![],
        )
        .await;
        execute(
            &runtime,
            "INSERT INTO session_documents(id,session_id,kind,body_format,body) VALUES ('doc-past','sess-past','summary','markdown','Agreed on Q4 roadmap')",
            vec![],
        )
        .await;
        execute(
            &runtime,
            "INSERT INTO session_participants(id,session_id,human_id,display_name,email,source) VALUES ('sp-past','sess-past','h-ada','Ada Lovelace','ada@acme.com','auto')",
            vec![],
        )
        .await;

        // Two distinct Google calendars whose events share the exact same raw provider event ID.
        execute(
            &runtime,
            "INSERT INTO calendars(id,tracking_id_calendar,name,provider,enabled) VALUES
                ('cal-work','work@example.com','Work','google',1),
                ('cal-personal','personal@example.com','Personal','google',1)",
            vec![],
        )
        .await;
        execute(
            &runtime,
            "INSERT INTO events(id,tracking_id_event,calendar_id,title,started_at,ended_at,is_all_day,provider,participants_json) VALUES
                ('ev-work','shared-raw-id','cal-work','Work Sync',?,?,0,'google',?),
                ('ev-personal','shared-raw-id','cal-personal','Personal Sync',?,?,0,'google',?),
                ('ev-direct','direct-raw-id','cal-work','Direct Priority Sync',?,?,0,'google',?)",
            vec![
                json!(start_10m),
                json!(end_10m),
                json!(r#"[{"name":"Ada Lovelace","email":"ada@acme.com"}]"#),
                json!(start_10m),
                json!(end_10m),
                json!(r#"[{"name":"Ada Lovelace","email":"ada@acme.com"}]"#),
                json!(start_10m),
                json!(end_10m),
                json!(r#"[{"name":"Ada Lovelace","email":"ada@acme.com"}]"#),
            ],
        )
        .await;

        // `ev-work` already has a non-empty note; `ev-personal` has no note yet.
        let work_body = r#"{"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"Work manual agenda"}]}]}"#;
        execute(
            &runtime,
            "INSERT INTO sessions(id,title,event_id,external_event_id,external_provider,event_json,created_at) VALUES
                ('sess-work','Work Sync','ev-work','shared-raw-id','google','{\"calendar_id\":\"cal-work\",\"tracking_id_calendar\":\"work@example.com\"}','2026-11-01T09:00:00Z')",
            vec![],
        )
        .await;
        execute(
            &runtime,
            "INSERT INTO session_documents(id,session_id,kind,body_format,body) VALUES ('sess-work','sess-work','note','prosemirror_json',?)",
            vec![json!(work_body)],
        )
        .await;

        // `ev-direct` has BOTH an older calendar-scoped fallback session AND a newer direct-linked
        // empty session. Direct `event_id` link must win over the older fallback.
        let fallback_body = r#"{"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"Older fallback agenda"}]}]}"#;
        let empty_body = r#"{"type":"doc","content":[{"type":"paragraph"}]}"#;
        execute(
            &runtime,
            "INSERT INTO sessions(id,title,event_id,external_event_id,external_provider,event_json,created_at) VALUES
                ('sess-fallback','Direct Priority Sync','','direct-raw-id','google','{\"calendar_id\":\"cal-work\",\"tracking_id_calendar\":\"work@example.com\"}','2026-11-01T08:00:00Z'),
                ('sess-direct','Direct Priority Sync','ev-direct','direct-raw-id','google','{\"calendar_id\":\"cal-work\",\"tracking_id_calendar\":\"work@example.com\"}','2026-11-02T08:00:00Z')",
            vec![],
        )
        .await;
        execute(
            &runtime,
            "INSERT INTO session_documents(id,session_id,kind,body_format,body) VALUES
                ('sess-fallback','sess-fallback','note','prosemirror_json',?),
                ('sess-direct','sess-direct','note','prosemirror_json',?)",
            vec![json!(fallback_body), json!(empty_body)],
        )
        .await;
        execute(
            &runtime,
            "INSERT INTO session_participants(id,session_id,human_id,display_name,email,source) VALUES
                ('sp-direct','sess-direct','h-ada','Ada Lovelace','ada@acme.com','auto')",
            vec![],
        )
        .await;

        let ai = Arc::new(
            AiServices::new(
                runtime.clone(),
                Arc::new(|_| {
                    let adapter: Arc<dyn ProviderAdapter> = Arc::new(BriefFakeProvider);
                    Box::pin(async move { Ok(adapter) })
                }),
                Arc::new(|_, _, _| Box::pin(async { Ok(json!({})) })),
                Arc::new(|_| false),
            )
            .unwrap(),
        );

        // 1. Personal calendar event with shared raw provider ID creates its own brief note rather
        // than matching `cal-work`'s `sess-work`.
        let personal_outcome = super::automation_runner::run_pre_meeting_briefs_for_event(
            &runtime,
            ai.clone(),
            "ev-personal".into(),
            None,
            None,
            10,
            start_ms,
            AUTOMATIONS_ONLY,
            CancellationToken::new(),
        )
        .unwrap()
        .receive()
        .await
        .unwrap();
        assert_eq!(
            personal_outcome,
            super::automation_runner::PreMeetingBriefRun::Written
        );
        let personal_sessions = execute(
            &runtime,
            "SELECT s.id, d.body FROM sessions s JOIN session_documents d ON d.session_id = s.id
             WHERE s.event_id = 'ev-personal' AND d.kind = 'note'",
            vec![],
        )
        .await;
        assert_eq!(personal_sessions.len(), 1);
        assert_ne!(personal_sessions[0]["id"], "sess-work");
        assert!(
            personal_sessions[0]["body"]
                .as_str()
                .unwrap()
                .contains("Prepared calendar-scoped brief")
        );
        let work_doc = execute(
            &runtime,
            "SELECT body FROM session_documents WHERE id = 'sess-work'",
            vec![],
        )
        .await;
        assert_eq!(work_doc[0]["body"], work_body);

        // 2. Direct `event_id` link beats an older calendar-scoped fallback session.
        let direct_outcome = super::automation_runner::run_pre_meeting_briefs_for_event(
            &runtime,
            ai,
            "ev-direct".into(),
            None,
            None,
            10,
            start_ms,
            AUTOMATIONS_ONLY,
            CancellationToken::new(),
        )
        .unwrap()
        .receive()
        .await
        .unwrap();
        assert_eq!(
            direct_outcome,
            super::automation_runner::PreMeetingBriefRun::Written
        );
        let direct_doc = execute(
            &runtime,
            "SELECT body FROM session_documents WHERE id = 'sess-direct'",
            vec![],
        )
        .await;
        assert!(
            direct_doc[0]["body"]
                .as_str()
                .unwrap()
                .contains("Prepared calendar-scoped brief")
        );
        let fallback_doc = execute(
            &runtime,
            "SELECT body FROM session_documents WHERE id = 'sess-fallback'",
            vec![],
        )
        .await;
        assert_eq!(fallback_doc[0]["body"], fallback_body);

        runtime.shutdown().await.unwrap();
    });
}

#[test]
fn automatic_brief_writes_a_notes_only_marked_brief_unless_switched_off_or_intelligence_disabled() {
    use crate::meeting::ai::{AiServices, ProviderAdapter, ProviderEvent, Request};
    use futures::StreamExt as _;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountingProvider(Arc<AtomicUsize>);
    impl ProviderAdapter for CountingProvider {
        fn stream(
            &self,
            _request: Request,
        ) -> futures::future::BoxFuture<
            'static,
            desktop_runtime::Result<
                futures::stream::BoxStream<'static, desktop_runtime::Result<ProviderEvent>>,
            >,
        > {
            self.0.fetch_add(1, Ordering::SeqCst);
            let reply = r#"{"opener":"Settle the Q4 roadmap owner","bullets":["Ada agreed on Q4 roadmap"]}"#;
            Box::pin(async move {
                Ok(futures::stream::iter(vec![Ok(ProviderEvent::Text(reply.to_owned()))]).boxed())
            })
        }
    }

    block_on(async {
        let (_directory, runtime) = start().await;
        let now = chrono::Utc::now();
        let starts = (now + chrono::Duration::minutes(45))
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let ends = (now + chrono::Duration::minutes(75))
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let start_ms = Some(
            chrono::DateTime::parse_from_rfc3339(&starts)
                .unwrap()
                .timestamp_millis(),
        );
        execute(
            &runtime,
            "INSERT INTO humans(id,name,email) VALUES ('h-ada','Ada Lovelace','ada@acme.com')",
            vec![],
        )
        .await;
        execute(
            &runtime,
            "INSERT INTO sessions(id,title,started_at,created_at) VALUES ('sess-past','Roadmap','2026-10-01T10:00:00Z','2026-10-01T10:00:00Z')",
            vec![],
        )
        .await;
        execute(
            &runtime,
            "INSERT INTO session_documents(id,session_id,kind,body_format,body) VALUES ('doc-past','sess-past','summary','markdown','Agreed on Q4 roadmap')",
            vec![],
        )
        .await;
        execute(
            &runtime,
            "INSERT INTO session_participants(id,session_id,human_id,display_name,email,source) VALUES ('sp-past','sess-past','h-ada','Ada Lovelace','ada@acme.com','auto')",
            vec![],
        )
        .await;
        execute(
            &runtime,
            "INSERT INTO calendars(id,tracking_id_calendar,name,provider,enabled) VALUES ('cal-work','work@example.com','Work','google',1)",
            vec![],
        )
        .await;
        execute(
            &runtime,
            "INSERT INTO events(id,tracking_id_event,calendar_id,title,started_at,ended_at,is_all_day,provider,participants_json) VALUES
                ('ev-auto','auto-raw-id','cal-work','Roadmap',?,?,0,'google',?)",
            vec![
                json!(starts),
                json!(ends),
                json!(r#"[{"name":"Ada Lovelace","email":"ada@acme.com"}]"#),
            ],
        )
        .await;

        let calls = Arc::new(AtomicUsize::new(0));
        let provider_calls = calls.clone();
        let ai = Arc::new(
            AiServices::new(
                runtime.clone(),
                Arc::new(move |_| {
                    let adapter: Arc<dyn ProviderAdapter> =
                        Arc::new(CountingProvider(provider_calls.clone()));
                    Box::pin(async move { Ok(adapter) })
                }),
                Arc::new(|_, _, _| Box::pin(async { Ok(json!({})) })),
                Arc::new(|_| false),
            )
            .unwrap(),
        );
        let run = |access| {
            super::automation_runner::run_pre_meeting_briefs_for_event(
                &runtime,
                ai.clone(),
                "ev-auto".into(),
                None,
                None,
                45,
                start_ms,
                access,
                CancellationToken::new(),
            )
            .unwrap()
            .receive()
        };
        let auto = super::automation_runner::BriefAccess {
            auto: true,
            automations: false,
        };
        let notes = || {
            execute(
                &runtime,
                "SELECT d.body, d.generation_metadata_json FROM sessions s
                 JOIN session_documents d ON d.session_id = s.id
                 WHERE s.event_id = 'ev-auto' AND d.kind = 'note'",
                vec![],
            )
        };

        let off = run(super::automation_runner::BriefAccess {
            auto: false,
            automations: false,
        })
        .await
        .unwrap();
        assert_eq!(off, super::automation_runner::PreMeetingBriefRun::DoneNoOp);

        execute(
            &runtime,
            "INSERT INTO app_settings(id,value_json) VALUES ('intelligence_disabled','true')",
            vec![],
        )
        .await;
        let disabled = run(auto).await.unwrap();
        assert_eq!(
            disabled,
            super::automation_runner::PreMeetingBriefRun::DoneNoOp
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert!(notes().await.is_empty());

        execute(
            &runtime,
            "UPDATE app_settings SET id = 'auto_pre_meeting_brief', value_json = 'false'
             WHERE id = 'intelligence_disabled'",
            vec![],
        )
        .await;
        let switched_off = run(auto).await.unwrap();
        assert_eq!(
            switched_off,
            super::automation_runner::PreMeetingBriefRun::DoneNoOp
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert!(notes().await.is_empty());
        let selected_before_switch_off = {
            let (handle, ai) = (runtime.clone(), ai.clone());
            runtime
                .service(move |_| async move {
                    super::open_note::brief::prepare_brief_for_event(
                        &handle,
                        &ai,
                        None,
                        "ev-auto".into(),
                        None,
                        &super::open_note::brief::CrmSourceFilter::None,
                        start_ms,
                        true,
                        CancellationToken::new(),
                    )
                    .await
                })
                .unwrap()
                .receive()
                .await
        };
        assert!(matches!(
            selected_before_switch_off,
            Err(ServiceError::Cancelled)
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert!(notes().await.is_empty());

        execute(
            &runtime,
            "DELETE FROM app_settings WHERE id = 'auto_pre_meeting_brief'",
            vec![],
        )
        .await;
        let written = run(auto).await.unwrap();
        assert_eq!(
            written,
            super::automation_runner::PreMeetingBriefRun::Written
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let rows = notes().await;
        assert_eq!(rows.len(), 1);
        let body = rows[0]["body"].as_str().unwrap();
        assert!(body.contains("Settle the Q4 roadmap owner"));
        let metadata: Value =
            serde_json::from_str(rows[0]["generation_metadata_json"].as_str().unwrap()).unwrap();
        assert_eq!(
            metadata["pre_meeting_brief"],
            json!(super::open_note::brief::brief_marker(body))
        );

        let again = run(auto).await.unwrap();
        assert_eq!(
            again,
            super::automation_runner::PreMeetingBriefRun::DoneNoOp
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        runtime.shutdown().await.unwrap();
    });
}

#[test]
fn multi_step_brief_workflow_uses_max_lead_and_merges_all_step_crm_sources() {
    use crate::meeting::ai::{AiServices, ProviderAdapter, ProviderEvent, Request};
    use futures::StreamExt as _;

    struct BriefFakeProvider;
    impl ProviderAdapter for BriefFakeProvider {
        fn stream(
            &self,
            _request: Request,
        ) -> futures::future::BoxFuture<
            'static,
            desktop_runtime::Result<
                futures::stream::BoxStream<'static, desktop_runtime::Result<ProviderEvent>>,
            >,
        > {
            let reply =
                r#"{"opener":"Review HubSpot pipeline","bullets":["Enterprise deal in Legal"]}"#;
            Box::pin(async move {
                Ok(futures::stream::iter(vec![Ok(ProviderEvent::Text(reply.to_owned()))]).boxed())
            })
        }
    }

    block_on(async {
        let (_directory, runtime) = start().await;
        // One workflow with a 5-min past-notes-only step followed by a 30-min HubSpot step.
        let workflows = json!([{
            "id": "wf-multi-brief",
            "name": "Multi-step Brief",
            "enabled": true,
            "trigger": "before_meeting",
            "steps": [
                {
                    "id": "step-notes",
                    "type": "pre_meeting_brief",
                    "leadMinutes": 5,
                    "crmProvider": "none"
                },
                {
                    "id": "step-hubspot",
                    "type": "pre_meeting_brief",
                    "leadMinutes": 30,
                    "crmProvider": "hubspot"
                }
            ]
        }]);
        execute(
            &runtime,
            "INSERT OR REPLACE INTO app_settings(id, value_json) VALUES ('automation_workflows', ?)",
            vec![json!(json!(workflows.to_string()).to_string())],
        )
        .await;

        let schedule = super::automation_runner::brief_automation_schedule(&runtime)
            .unwrap()
            .receive()
            .await
            .unwrap();
        assert_eq!(schedule.max_lead_minutes, Some(30));

        let now = chrono::Utc::now();
        let start_20m = (now + chrono::Duration::minutes(20))
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let end_20m = (now + chrono::Duration::minutes(50))
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let start_ms = Some(
            chrono::DateTime::parse_from_rfc3339(&start_20m)
                .unwrap()
                .timestamp_millis(),
        );
        execute(
            &runtime,
            "INSERT INTO events(id,title,started_at,ended_at,is_all_day,participants_json) VALUES
                ('ev-multi','Acme Enterprise Review',?,?,0,?)",
            vec![
                json!(start_20m),
                json!(end_20m),
                json!(r#"[{"name":"Ada Lovelace","email":"ada@acme.com"}]"#),
            ],
        )
        .await;

        let ai = Arc::new(
            AiServices::new(
                runtime.clone(),
                Arc::new(|_| {
                    let adapter: Arc<dyn ProviderAdapter> = Arc::new(BriefFakeProvider);
                    Box::pin(async move { Ok(adapter) })
                }),
                Arc::new(|_, _, _| Box::pin(async { Ok(json!({})) })),
                Arc::new(|_| false),
            )
            .unwrap(),
        );
        let (address, worker) = provider_fixture(vec![
            (
                "/nango/connections",
                200,
                json!({"connections":[{"integration_id":"hubspot","connection_id":"hs-1","status":"connected"}]}),
            ),
            (
                "/crm/contact-context",
                200,
                json!({
                    "contact": {"id": "101", "name": "Ada Lovelace", "email": "ada@acme.com", "companyName": "Acme"},
                    "deals": [{"name": "Acme Enterprise", "stage": "Legal"}],
                    "notes": []
                }),
            ),
        ]);
        let client = super::automation_runner::AutomationClient::new(
            &address,
            "fixture-token".into(),
            "me@anarlog.com".into(),
        )
        .unwrap();

        // At 20 minutes before start (outside step 1's 5m window, inside step 2's 30m window),
        // execution must honor step 2's lead time and HubSpot source.
        let written = super::automation_runner::run_pre_meeting_briefs_for_event(
            &runtime,
            ai.clone(),
            "ev-multi".into(),
            None,
            Some(client),
            20,
            start_ms,
            AUTOMATIONS_ONLY,
            CancellationToken::new(),
        )
        .unwrap()
        .receive()
        .await
        .unwrap();
        assert_eq!(
            written,
            super::automation_runner::PreMeetingBriefRun::Written
        );
        let bodies = worker.join().unwrap();
        assert_eq!(bodies[1]["provider"], "hubspot");
        assert_eq!(bodies[1]["email"], "ada@acme.com");

        // Workflow-level deduplication records the session once and blocks a second run.
        let stored_rows = execute(
            &runtime,
            "SELECT value_json FROM app_settings WHERE id='automation_workflows'",
            vec![],
        )
        .await;
        let stored: Value = serde_json::from_str(
            serde_json::from_str::<String>(stored_rows[0]["value_json"].as_str().unwrap())
                .unwrap()
                .as_str(),
        )
        .unwrap();
        let processed = stored[0]["processedSessionIds"].as_array().unwrap();
        assert_eq!(processed.len(), 1);

        let rerun = super::automation_runner::run_pre_meeting_briefs_for_event(
            &runtime,
            ai,
            "ev-multi".into(),
            None,
            None,
            19,
            start_ms,
            AUTOMATIONS_ONLY,
            CancellationToken::new(),
        )
        .unwrap()
        .receive()
        .await
        .unwrap();
        assert_eq!(
            rerun,
            super::automation_runner::PreMeetingBriefRun::DoneNoOp
        );

        runtime.shutdown().await.unwrap();
    });
}

#[test]
fn crm_update_skips_ambiguous_attendee_and_updates_remaining_contacts() {
    block_on(async {
        let (_directory, runtime) = start().await;
        execute(
            &runtime,
            "INSERT INTO app_settings(id,value_json) VALUES
                ('automation_crm_update_enabled','true'),
                ('automation_crm_update_target',?)",
            vec![json!(
                json!(r#"{"id":"hubspot","name":"HubSpot"}"#).to_string()
            )],
        )
        .await;

        let connections = json!({
            "connections": [{"integration_id": "hubspot", "connection_id": "hs-conn-1", "status": "connected"}]
        });

        // 1. Ambiguous first attendee (409 ambiguous_contact) must not block the second attendee.
        let session = note_with_summary(&runtime).await;
        execute(
            &runtime,
            "INSERT INTO humans(id,name) VALUES ('h-alex','Alex Smith'),('h-ada','Ada Lovelace')",
            vec![],
        )
        .await;
        execute(
            &runtime,
            "INSERT INTO session_participants(id,session_id,human_id,display_name,email,source) VALUES
                ('sp-amb-1',?,'h-alex','Alex Smith','','auto'),
                ('sp-amb-2',?,'h-ada','Ada Lovelace','ada@acme.com','auto')",
            vec![json!(session.0), json!(session.0)],
        )
        .await;

        let (address, worker) = provider_fixture(vec![
            ("/nango/connections", 200, connections.clone()),
            (
                "/crm/log-note",
                409,
                json!({"error": {"code": "ambiguous_contact", "message": "Multiple contacts match Alex Smith"}}),
            ),
            (
                "/crm/log-note",
                200,
                json!({"contactId": "c-101", "noteId": "n-1"}),
            ),
        ]);
        let client = super::automation_runner::AutomationClient::new(
            &address,
            "fixture-token".into(),
            "me@anarlog.com".into(),
        )
        .unwrap();
        let messages = super::automation_runner::run_starters(
            &runtime,
            super::automation_runner::Trigger::NoteEnhanced,
            session.clone(),
            Some(client),
        )
        .unwrap()
        .receive()
        .await
        .unwrap();
        let bodies = worker.join().unwrap();
        assert_eq!(bodies.len(), 3);
        assert_eq!(bodies[1]["name"], "Alex Smith");
        assert_eq!(bodies[2]["email"], "ada@acme.com");
        assert_eq!(
            messages,
            ["Logged note in HubSpot; skipped Alex Smith (multiple matching contacts)"]
        );

        // Deduplication stays intact for the note whose write succeeded.
        let replay = super::automation_runner::run_starters(
            &runtime,
            super::automation_runner::Trigger::NoteEnhanced,
            session,
            None,
        )
        .unwrap()
        .receive()
        .await
        .unwrap();
        assert!(replay.is_empty(), "{replay:?}");

        // 2. When 0 writes succeed and attendees are ambiguous, report cleanly without erroring.
        let session_all_ambiguous = runtime
            .create_note("All Ambiguous Sync".into())
            .unwrap()
            .receive()
            .await
            .unwrap()
            .summary
            .id;
        execute(
            &runtime,
            "INSERT INTO session_documents(id,session_id,kind,body_format,body) VALUES ('sum-amb',?,'summary','markdown','Summary text')",
            vec![json!(session_all_ambiguous.0)],
        )
        .await;
        execute(
            &runtime,
            "INSERT INTO session_participants(id,session_id,human_id,display_name,email,source) VALUES
                ('sp-amb-only',?,'h-alex','Alex Smith','','auto')",
            vec![json!(session_all_ambiguous.0)],
        )
        .await;
        let (address, worker) = provider_fixture(vec![
            ("/nango/connections", 200, connections.clone()),
            (
                "/crm/log-note",
                409,
                json!({"error": {"code": "ambiguous_contact", "message": "Multiple contacts match Alex Smith"}}),
            ),
        ]);
        let client = super::automation_runner::AutomationClient::new(
            &address,
            "fixture-token".into(),
            "me@anarlog.com".into(),
        )
        .unwrap();
        let all_amb_messages = super::automation_runner::run_starters(
            &runtime,
            super::automation_runner::Trigger::NoteEnhanced,
            session_all_ambiguous,
            Some(client),
        )
        .unwrap()
        .receive()
        .await
        .unwrap();
        worker.join().unwrap();
        assert_eq!(
            all_amb_messages,
            ["Skipped Alex Smith in HubSpot (multiple matching contacts)"]
        );

        // 3. Non-ambiguous_contact HTTP 409 responses still take the error path.
        let session_other_409 = runtime
            .create_note("Other 409 Sync".into())
            .unwrap()
            .receive()
            .await
            .unwrap()
            .summary
            .id;
        execute(
            &runtime,
            "INSERT INTO session_documents(id,session_id,kind,body_format,body) VALUES ('sum-409',?,'summary','markdown','Summary text')",
            vec![json!(session_other_409.0)],
        )
        .await;
        execute(
            &runtime,
            "INSERT INTO session_participants(id,session_id,human_id,display_name,email,source) VALUES
                ('sp-other-409',?,'h-ada','Ada Lovelace','ada@acme.com','auto')",
            vec![json!(session_other_409.0)],
        )
        .await;
        let (address, worker) = provider_fixture(vec![
            ("/nango/connections", 200, connections),
            (
                "/crm/log-note",
                409,
                json!({"error": {"code": "conflict", "message": "Concurrent update"}}),
            ),
        ]);
        let client = super::automation_runner::AutomationClient::new(
            &address,
            "fixture-token".into(),
            "me@anarlog.com".into(),
        )
        .unwrap();
        let other_409_messages = super::automation_runner::run_starters(
            &runtime,
            super::automation_runner::Trigger::NoteEnhanced,
            session_other_409,
            Some(client),
        )
        .unwrap()
        .receive()
        .await
        .unwrap();
        worker.join().unwrap();
        assert!(
            other_409_messages[0].contains("HTTP 409"),
            "{other_409_messages:?}"
        );

        runtime.shutdown().await.unwrap();
    });
}

#[test]
fn crm_update_pre_dispatch_token_failure_releases_reservation_while_post_dispatch_error_retains_it()
{
    use std::sync::atomic::{AtomicUsize, Ordering};

    block_on(async {
        let (_directory, runtime) = start().await;
        execute(
            &runtime,
            "INSERT INTO humans(id,name) VALUES ('h1','Ada Lovelace'),('h2','Grace Hopper')",
            vec![],
        )
        .await;
        execute(
            &runtime,
            "INSERT INTO app_settings(id,value_json) VALUES
                ('automation_crm_update_enabled','true'),
                ('automation_crm_update_target',?)",
            vec![json!(
                json!(r#"{"id":"hubspot","name":"HubSpot"}"#).to_string()
            )],
        )
        .await;
        let connections = json!({
            "connections": [{"integration_id": "hubspot", "connection_id": "hs-conn-1", "status": "connected"}]
        });

        // 1. Starter: token lease succeeds for `/nango/connections` then fails BEFORE first POST.
        // Reservation must be released so a retry with a valid token succeeds.
        let starter_session = note_with_summary(&runtime).await;
        execute(
            &runtime,
            "INSERT INTO session_participants(id,session_id,human_id,display_name,email,source) VALUES
                ('sp-tok-1',?,'h1','Ada Lovelace','ada@acme.com','auto')",
            vec![json!(starter_session.0)],
        )
        .await;
        let (address, worker) =
            provider_fixture(vec![("/nango/connections", 200, connections.clone())]);
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_hook = calls.clone();
        let flaky_client = super::automation_runner::AutomationClient::with_token_provider(
            &address,
            Arc::new(move || {
                let n = calls_hook.fetch_add(1, Ordering::SeqCst);
                Box::pin(async move {
                    if n == 0 {
                        Ok(Arc::<str>::from("fixture-token"))
                    } else {
                        Err(desktop_runtime::ServiceError::Failed(
                            "Token lease failed".into(),
                        ))
                    }
                })
            }),
            "me@anarlog.com".into(),
        )
        .unwrap();
        let failed = super::automation_runner::run_starters(
            &runtime,
            super::automation_runner::Trigger::NoteEnhanced,
            starter_session.clone(),
            Some(flaky_client),
        )
        .unwrap()
        .receive()
        .await
        .unwrap();
        worker.join().unwrap();
        assert!(failed[0].contains("Token lease failed"), "{failed:?}");

        let (address, worker) = provider_fixture(vec![
            ("/nango/connections", 200, connections.clone()),
            (
                "/crm/log-note",
                200,
                json!({"contactId": "c-101", "noteId": "n-1"}),
            ),
        ]);
        let healthy_client = super::automation_runner::AutomationClient::new(
            &address,
            "fixture-token".into(),
            "me@anarlog.com".into(),
        )
        .unwrap();
        let retried = super::automation_runner::run_starters(
            &runtime,
            super::automation_runner::Trigger::NoteEnhanced,
            starter_session,
            Some(healthy_client),
        )
        .unwrap()
        .receive()
        .await
        .unwrap();
        worker.join().unwrap();
        assert_eq!(retried, ["Logged note in HubSpot"]);

        // 2. Workflow (step 0 = crm_update): pre-dispatch token failure releases `processedSessionIds`.
        let workflows = json!([{
            "id": "wf-crm-first",
            "name": "CRM First",
            "enabled": true,
            "trigger": "note_enhanced",
            "steps": [{
                "id": "step-crm",
                "type": "crm_update",
                "target": {"id": "hubspot", "name": "HubSpot"}
            }]
        }]);
        execute(
            &runtime,
            "INSERT OR REPLACE INTO app_settings(id, value_json) VALUES ('automation_workflows', ?)",
            vec![json!(json!(workflows.to_string()).to_string())],
        )
        .await;
        let wf_session = runtime
            .create_note("Workflow Token Test".into())
            .unwrap()
            .receive()
            .await
            .unwrap()
            .summary
            .id;
        execute(
            &runtime,
            "INSERT INTO session_documents(id,session_id,kind,body_format,body) VALUES ('sum-wf-tok',?,'summary','markdown','Summary text')",
            vec![json!(wf_session.0)],
        )
        .await;
        execute(
            &runtime,
            "INSERT INTO session_participants(id,session_id,human_id,display_name,email,source) VALUES
                ('sp-wf-tok',?,'h1','Ada Lovelace','ada@acme.com','auto')",
            vec![json!(wf_session.0)],
        )
        .await;
        let (address, worker) =
            provider_fixture(vec![("/nango/connections", 200, connections.clone())]);
        let wf_calls = Arc::new(AtomicUsize::new(0));
        let wf_calls_hook = wf_calls.clone();
        let wf_flaky = super::automation_runner::AutomationClient::with_token_provider(
            &address,
            Arc::new(move || {
                let n = wf_calls_hook.fetch_add(1, Ordering::SeqCst);
                Box::pin(async move {
                    if n == 0 {
                        Ok(Arc::<str>::from("fixture-token"))
                    } else {
                        Err(desktop_runtime::ServiceError::Failed(
                            "Token lease failed".into(),
                        ))
                    }
                })
            }),
            "me@anarlog.com".into(),
        )
        .unwrap();
        let wf_err = super::automation_runner::run(
            &runtime,
            "wf-crm-first".into(),
            wf_session.clone(),
            Some(wf_flaky),
        )
        .unwrap()
        .receive()
        .await
        .unwrap_err();
        worker.join().unwrap();
        assert!(wf_err.to_string().contains("Token lease failed"));

        let (address, worker) = provider_fixture(vec![
            ("/nango/connections", 200, connections.clone()),
            (
                "/crm/log-note",
                200,
                json!({"contactId": "c-101", "noteId": "n-2"}),
            ),
        ]);
        let wf_healthy = super::automation_runner::AutomationClient::new(
            &address,
            "fixture-token".into(),
            "me@anarlog.com".into(),
        )
        .unwrap();
        let wf_ok = super::automation_runner::run(
            &runtime,
            "wf-crm-first".into(),
            wf_session,
            Some(wf_healthy),
        )
        .unwrap()
        .receive()
        .await
        .unwrap();
        worker.join().unwrap();
        assert_eq!(wf_ok, "Logged note in HubSpot");

        // 3. Error AFTER POST dispatch (HTTP 500) retains starter reservation (unknown write outcome).
        let dispatched_session = runtime
            .create_note("Post-dispatch 500".into())
            .unwrap()
            .receive()
            .await
            .unwrap()
            .summary
            .id;
        execute(
            &runtime,
            "INSERT INTO session_documents(id,session_id,kind,body_format,body) VALUES ('sum-500',?,'summary','markdown','Summary text')",
            vec![json!(dispatched_session.0)],
        )
        .await;
        execute(
            &runtime,
            "INSERT INTO session_participants(id,session_id,human_id,display_name,email,source) VALUES
                ('sp-500',?,'h1','Ada Lovelace','ada@acme.com','auto')",
            vec![json!(dispatched_session.0)],
        )
        .await;
        let (address, worker) = provider_fixture(vec![
            ("/nango/connections", 200, connections.clone()),
            (
                "/crm/log-note",
                500,
                json!({"error": {"code": "internal_server_error"}}),
            ),
        ]);
        let client_500 = super::automation_runner::AutomationClient::new(
            &address,
            "fixture-token".into(),
            "me@anarlog.com".into(),
        )
        .unwrap();
        let err_500 = super::automation_runner::run_starters(
            &runtime,
            super::automation_runner::Trigger::NoteEnhanced,
            dispatched_session.clone(),
            Some(client_500),
        )
        .unwrap()
        .receive()
        .await
        .unwrap();
        worker.join().unwrap();
        assert!(err_500[0].contains("HTTP 500"), "{err_500:?}");
        let replay_500 = super::automation_runner::run_starters(
            &runtime,
            super::automation_runner::Trigger::NoteEnhanced,
            dispatched_session,
            None,
        )
        .unwrap()
        .receive()
        .await
        .unwrap();
        assert!(
            replay_500.is_empty(),
            "post-dispatch 500 must retain reservation"
        );

        // 4. Token failure AFTER an earlier attendee write succeeded retains reservation.
        let partial_session = runtime
            .create_note("Partial then token fail".into())
            .unwrap()
            .receive()
            .await
            .unwrap()
            .summary
            .id;
        execute(
            &runtime,
            "INSERT INTO session_documents(id,session_id,kind,body_format,body) VALUES ('sum-part-tok',?,'summary','markdown','Summary text')",
            vec![json!(partial_session.0)],
        )
        .await;
        execute(
            &runtime,
            "INSERT INTO session_participants(id,session_id,human_id,display_name,email,source) VALUES
                ('sp-pt-1',?,'h1','Ada Lovelace','ada@acme.com','auto'),
                ('sp-pt-2',?,'h2','Grace Hopper','grace@acme.com','auto')",
            vec![json!(partial_session.0), json!(partial_session.0)],
        )
        .await;
        let (address, worker) = provider_fixture(vec![
            ("/nango/connections", 200, connections),
            (
                "/crm/log-note",
                200,
                json!({"contactId": "c-101", "noteId": "n-3"}),
            ),
        ]);
        let partial_calls = Arc::new(AtomicUsize::new(0));
        let partial_calls_hook = partial_calls.clone();
        let partial_client = super::automation_runner::AutomationClient::with_token_provider(
            &address,
            Arc::new(move || {
                let n = partial_calls_hook.fetch_add(1, Ordering::SeqCst);
                Box::pin(async move {
                    if n < 2 {
                        Ok(Arc::<str>::from("fixture-token"))
                    } else {
                        Err(desktop_runtime::ServiceError::Failed(
                            "Token expired mid-loop".into(),
                        ))
                    }
                })
            }),
            "me@anarlog.com".into(),
        )
        .unwrap();
        let partial_err = super::automation_runner::run_starters(
            &runtime,
            super::automation_runner::Trigger::NoteEnhanced,
            partial_session.clone(),
            Some(partial_client),
        )
        .unwrap()
        .receive()
        .await
        .unwrap();
        worker.join().unwrap();
        assert!(
            partial_err[0].contains("Token expired mid-loop")
                && partial_err[0].contains("after logging notes on 1 contacts"),
            "{partial_err:?}"
        );
        let replay_partial = super::automation_runner::run_starters(
            &runtime,
            super::automation_runner::Trigger::NoteEnhanced,
            partial_session,
            None,
        )
        .unwrap()
        .receive()
        .await
        .unwrap();
        assert!(
            replay_partial.is_empty(),
            "partial write followed by token failure must retain reservation"
        );

        runtime.shutdown().await.unwrap();
    });
}

#[test]
fn scheduled_brief_revalidates_current_event_start_before_writing() {
    use crate::meeting::ai::{AiServices, ProviderAdapter, ProviderEvent, Request};
    use futures::StreamExt as _;

    struct ReschedulingProvider {
        runtime: RuntimeHandle,
        reschedule: Option<(&'static str, String)>,
    }
    impl ProviderAdapter for ReschedulingProvider {
        fn stream(
            &self,
            _request: Request,
        ) -> futures::future::BoxFuture<
            'static,
            desktop_runtime::Result<
                futures::stream::BoxStream<'static, desktop_runtime::Result<ProviderEvent>>,
            >,
        > {
            let runtime = self.runtime.clone();
            let reschedule = self.reschedule.clone();
            let reply = r#"{"opener":"Prepared fresh brief","bullets":["Key point"]}"#;
            Box::pin(async move {
                if let Some((event_id, started_at)) = reschedule {
                    execute(
                        &runtime,
                        "UPDATE events SET started_at = ? WHERE id = ?",
                        vec![json!(started_at), json!(event_id)],
                    )
                    .await;
                }
                Ok(futures::stream::iter(vec![Ok(ProviderEvent::Text(reply.to_owned()))]).boxed())
            })
        }
    }

    block_on(async {
        let (_directory, runtime) = start().await;
        execute(
            &runtime,
            "INSERT INTO app_settings(id,value_json) VALUES
                ('automation_pre_meeting_brief_enabled','true'),
                ('automation_pre_meeting_brief_config',?)",
            vec![json!(
                json!(r#"{"leadMinutes":30,"crmProvider":"none"}"#).to_string()
            )],
        )
        .await;
        execute(
            &runtime,
            "INSERT INTO humans(id,name,email) VALUES ('h-ada','Ada Lovelace','ada@acme.com')",
            vec![],
        )
        .await;
        execute(
            &runtime,
            "INSERT INTO sessions(id,title,started_at,created_at) VALUES ('sess-past','Past Sync','2026-10-01T10:00:00Z','2026-10-01T10:00:00Z')",
            vec![],
        )
        .await;
        execute(
            &runtime,
            "INSERT INTO session_documents(id,session_id,kind,body_format,body) VALUES ('doc-past','sess-past','summary','markdown','Agreed on Q4 plan')",
            vec![],
        )
        .await;
        execute(
            &runtime,
            "INSERT INTO session_participants(id,session_id,human_id,display_name,email,source) VALUES ('sp-past','sess-past','h-ada','Ada Lovelace','ada@acme.com','auto')",
            vec![],
        )
        .await;

        let now = chrono::Utc::now();
        let start_15m = (now + chrono::Duration::minutes(15))
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let end_15m = (now + chrono::Duration::minutes(45))
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let start_15m_ms = chrono::DateTime::parse_from_rfc3339(&start_15m)
            .unwrap()
            .timestamp_millis();
        let started_past =
            (now - chrono::Duration::minutes(2)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let start_25m = (now + chrono::Duration::minutes(25))
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let start_25m_ms = chrono::DateTime::parse_from_rfc3339(&start_25m)
            .unwrap()
            .timestamp_millis();

        execute(
            &runtime,
            "INSERT INTO events(id,title,started_at,ended_at,is_all_day,participants_json) VALUES
                ('ev-moved-past','Moved Earlier',?,?,0,?),
                ('ev-moved-later','Moved Later',?,?,0,?),
                ('ev-linked-moved','Linked Moved Earlier',?,?,0,?),
                ('ev-unchanged','Unchanged Meeting',?,?,0,?)",
            vec![
                json!(start_15m),
                json!(end_15m),
                json!(r#"[{"name":"Ada Lovelace","email":"ada@acme.com"}]"#),
                json!(start_15m),
                json!(end_15m),
                json!(r#"[{"name":"Ada Lovelace","email":"ada@acme.com"}]"#),
                json!(start_15m),
                json!(end_15m),
                json!(r#"[{"name":"Ada Lovelace","email":"ada@acme.com"}]"#),
                json!(start_15m),
                json!(end_15m),
                json!(r#"[{"name":"Ada Lovelace","email":"ada@acme.com"}]"#),
            ],
        )
        .await;

        // Pre-link an empty note for `ev-linked-moved` to exercise the linked-session path.
        let empty_doc = r#"{"type":"doc","content":[{"type":"paragraph"}]}"#;
        execute(
            &runtime,
            "INSERT INTO sessions(id,title,event_id) VALUES ('sess-linked-moved','Linked Moved Earlier','ev-linked-moved')",
            vec![],
        )
        .await;
        execute(
            &runtime,
            "INSERT INTO session_documents(id,session_id,kind,body_format,body) VALUES ('sess-linked-moved','sess-linked-moved','note','prosemirror_json',?)",
            vec![json!(empty_doc)],
        )
        .await;
        execute(
            &runtime,
            "INSERT INTO session_participants(id,session_id,human_id,display_name,email,source) VALUES ('sp-lm','sess-linked-moved','h-ada','Ada Lovelace','ada@acme.com','auto')",
            vec![],
        )
        .await;

        let make_ai = |rt: &RuntimeHandle, reschedule: Option<(&'static str, String)>| {
            let provider_rt = rt.clone();
            Arc::new(
                AiServices::new(
                    rt.clone(),
                    Arc::new(move |_| {
                        let adapter: Arc<dyn ProviderAdapter> = Arc::new(ReschedulingProvider {
                            runtime: provider_rt.clone(),
                            reschedule: reschedule.clone(),
                        });
                        Box::pin(async move { Ok(adapter) })
                    }),
                    Arc::new(|_, _, _| Box::pin(async { Ok(json!({})) })),
                    Arc::new(|_| false),
                )
                .unwrap(),
            )
        };

        // 1. Event moved earlier during generation so it has already started -> discarded, no note created.
        let ai_past = make_ai(&runtime, Some(("ev-moved-past", started_past.clone())));
        let moved_past_outcome = super::automation_runner::run_pre_meeting_briefs_for_event(
            &runtime,
            ai_past,
            "ev-moved-past".into(),
            None,
            None,
            15,
            Some(start_15m_ms),
            AUTOMATIONS_ONLY,
            CancellationToken::new(),
        )
        .unwrap()
        .receive()
        .await
        .unwrap();
        assert_eq!(
            moved_past_outcome,
            super::automation_runner::PreMeetingBriefRun::DoneNoOp
        );
        assert!(
            execute(
                &runtime,
                "SELECT id FROM sessions WHERE event_id = 'ev-moved-past'",
                vec![],
            )
            .await
            .is_empty()
        );

        // 2. Event moved later during generation -> stale brief discarded as RetryLater (not
        // permanently skipped), no note created, and running for the updated start time succeeds.
        let ai_later = make_ai(&runtime, Some(("ev-moved-later", start_25m)));
        let moved_later_outcome = super::automation_runner::run_pre_meeting_briefs_for_event(
            &runtime,
            ai_later,
            "ev-moved-later".into(),
            None,
            None,
            15,
            Some(start_15m_ms),
            AUTOMATIONS_ONLY,
            CancellationToken::new(),
        )
        .unwrap()
        .receive()
        .await
        .unwrap();
        assert_eq!(
            moved_later_outcome,
            super::automation_runner::PreMeetingBriefRun::RetryLater
        );
        assert!(
            execute(
                &runtime,
                "SELECT id FROM sessions WHERE event_id = 'ev-moved-later'",
                vec![],
            )
            .await
            .is_empty()
        );

        let ai_noop = make_ai(&runtime, None);
        let rescheduled_run = super::automation_runner::run_pre_meeting_briefs_for_event(
            &runtime,
            ai_noop.clone(),
            "ev-moved-later".into(),
            None,
            None,
            25,
            Some(start_25m_ms),
            AUTOMATIONS_ONLY,
            CancellationToken::new(),
        )
        .unwrap()
        .receive()
        .await
        .unwrap();
        assert_eq!(
            rescheduled_run,
            super::automation_runner::PreMeetingBriefRun::Written
        );

        // 3. Linked-session path: event moved earlier during generation -> memo stays empty.
        let ai_linked = make_ai(&runtime, Some(("ev-linked-moved", started_past)));
        let linked_outcome = super::automation_runner::run_pre_meeting_briefs_for_event(
            &runtime,
            ai_linked,
            "ev-linked-moved".into(),
            None,
            None,
            15,
            Some(start_15m_ms),
            AUTOMATIONS_ONLY,
            CancellationToken::new(),
        )
        .unwrap()
        .receive()
        .await
        .unwrap();
        assert_eq!(
            linked_outcome,
            super::automation_runner::PreMeetingBriefRun::DoneNoOp
        );
        let linked_doc = execute(
            &runtime,
            "SELECT body FROM session_documents WHERE id = 'sess-linked-moved'",
            vec![],
        )
        .await;
        assert_eq!(linked_doc[0]["body"], empty_doc);

        // 4. Unchanged future event still accepts the brief.
        let unchanged_outcome = super::automation_runner::run_pre_meeting_briefs_for_event(
            &runtime,
            ai_noop,
            "ev-unchanged".into(),
            None,
            None,
            15,
            Some(start_15m_ms),
            AUTOMATIONS_ONLY,
            CancellationToken::new(),
        )
        .unwrap()
        .receive()
        .await
        .unwrap();
        assert_eq!(
            unchanged_outcome,
            super::automation_runner::PreMeetingBriefRun::Written
        );

        runtime.shutdown().await.unwrap();
    });
}

#[test]
fn unusable_ai_brief_reply_returns_retryable_error_while_missing_sources_skips() {
    use crate::meeting::ai::{AiServices, ProviderAdapter, ProviderEvent, Request};
    use futures::StreamExt as _;

    struct StaticBriefProvider(&'static str);
    impl ProviderAdapter for StaticBriefProvider {
        fn stream(
            &self,
            _request: Request,
        ) -> futures::future::BoxFuture<
            'static,
            desktop_runtime::Result<
                futures::stream::BoxStream<'static, desktop_runtime::Result<ProviderEvent>>,
            >,
        > {
            let reply = self.0.to_owned();
            Box::pin(async move {
                Ok(futures::stream::iter(vec![Ok(ProviderEvent::Text(reply))]).boxed())
            })
        }
    }

    block_on(async {
        let (_directory, runtime) = start().await;
        execute(
            &runtime,
            "INSERT INTO app_settings(id,value_json) VALUES
                ('automation_pre_meeting_brief_enabled','true'),
                ('automation_pre_meeting_brief_config',?)",
            vec![json!(
                json!(r#"{"leadMinutes":30,"crmProvider":"none"}"#).to_string()
            )],
        )
        .await;
        execute(
            &runtime,
            "INSERT INTO humans(id,name,email) VALUES ('h-ada','Ada Lovelace','ada@acme.com')",
            vec![],
        )
        .await;
        execute(
            &runtime,
            "INSERT INTO sessions(id,title,started_at,created_at) VALUES ('sess-past','Past Sync','2026-10-01T10:00:00Z','2026-10-01T10:00:00Z')",
            vec![],
        )
        .await;
        execute(
            &runtime,
            "INSERT INTO session_documents(id,session_id,kind,body_format,body) VALUES ('doc-past','sess-past','summary','markdown','Agreed on Q4 plan')",
            vec![],
        )
        .await;
        execute(
            &runtime,
            "INSERT INTO session_participants(id,session_id,human_id,display_name,email,source) VALUES ('sp-past','sess-past','h-ada','Ada Lovelace','ada@acme.com','auto')",
            vec![],
        )
        .await;

        let now = chrono::Utc::now();
        let start_15m = (now + chrono::Duration::minutes(15))
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let end_15m = (now + chrono::Duration::minutes(45))
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let start_15m_ms = chrono::DateTime::parse_from_rfc3339(&start_15m)
            .unwrap()
            .timestamp_millis();

        execute(
            &runtime,
            "INSERT INTO events(id,title,started_at,ended_at,is_all_day,participants_json) VALUES
                ('ev-bad-ai','Has Context',?,?,0,?),
                ('ev-linked-bad-ai','Linked Has Context',?,?,0,?),
                ('ev-no-context','No Context',?,?,0,?)",
            vec![
                json!(start_15m),
                json!(end_15m),
                json!(r#"[{"name":"Ada Lovelace","email":"ada@acme.com"}]"#),
                json!(start_15m),
                json!(end_15m),
                json!(r#"[{"name":"Ada Lovelace","email":"ada@acme.com"}]"#),
                json!(start_15m),
                json!(end_15m),
                json!(r#"[{"name":"Nobody Known","email":"nobody@nowhere.test"}]"#),
            ],
        )
        .await;
        let empty_doc = r#"{"type":"doc","content":[{"type":"paragraph"}]}"#;
        execute(
            &runtime,
            "INSERT INTO sessions(id,title,event_id) VALUES ('sess-linked-bad','Linked Has Context','ev-linked-bad-ai')",
            vec![],
        )
        .await;
        execute(
            &runtime,
            "INSERT INTO session_documents(id,session_id,kind,body_format,body) VALUES ('sess-linked-bad','sess-linked-bad','note','prosemirror_json',?)",
            vec![json!(empty_doc)],
        )
        .await;
        execute(
            &runtime,
            "INSERT INTO session_participants(id,session_id,human_id,display_name,email,source) VALUES ('sp-lb','sess-linked-bad','h-ada','Ada Lovelace','ada@acme.com','auto')",
            vec![],
        )
        .await;

        let bad_ai = Arc::new(
            AiServices::new(
                runtime.clone(),
                Arc::new(|_| {
                    let adapter: Arc<dyn ProviderAdapter> =
                        Arc::new(StaticBriefProvider("Unable to generate a brief."));
                    Box::pin(async move { Ok(adapter) })
                }),
                Arc::new(|_, _, _| Box::pin(async { Ok(json!({})) })),
                Arc::new(|_| false),
            )
            .unwrap(),
        );
        let good_ai = Arc::new(
            AiServices::new(
                runtime.clone(),
                Arc::new(|_| {
                    let adapter: Arc<dyn ProviderAdapter> = Arc::new(StaticBriefProvider(
                        r#"{"opener":"Recovered brief","bullets":["Point one"]}"#,
                    ));
                    Box::pin(async move { Ok(adapter) })
                }),
                Arc::new(|_, _, _| Box::pin(async { Ok(json!({})) })),
                Arc::new(|_| false),
            )
            .unwrap(),
        );

        // 1. Event path: unusable AI reply returns Err (retryable) without creating a note.
        assert!(
            super::automation_runner::run_pre_meeting_briefs_for_event(
                &runtime,
                bad_ai.clone(),
                "ev-bad-ai".into(),
                None,
                None,
                15,
                Some(start_15m_ms),
                AUTOMATIONS_ONLY,
                CancellationToken::new(),
            )
            .unwrap()
            .receive()
            .await
            .is_err()
        );
        assert!(
            execute(
                &runtime,
                "SELECT id FROM sessions WHERE event_id = 'ev-bad-ai'",
                vec![],
            )
            .await
            .is_empty()
        );

        // 2. Linked-session path: unusable AI reply returns Err without marking processed, so a
        // subsequent retry with a good AI reply succeeds.
        assert!(
            super::automation_runner::run_pre_meeting_briefs_for_event(
                &runtime,
                bad_ai.clone(),
                "ev-linked-bad-ai".into(),
                None,
                None,
                15,
                Some(start_15m_ms),
                AUTOMATIONS_ONLY,
                CancellationToken::new(),
            )
            .unwrap()
            .receive()
            .await
            .is_err()
        );
        let recovered = super::automation_runner::run_pre_meeting_briefs_for_event(
            &runtime,
            good_ai,
            "ev-linked-bad-ai".into(),
            None,
            None,
            15,
            Some(start_15m_ms),
            AUTOMATIONS_ONLY,
            CancellationToken::new(),
        )
        .unwrap()
        .receive()
        .await
        .unwrap();
        assert_eq!(
            recovered,
            super::automation_runner::PreMeetingBriefRun::Written
        );

        // 3. Missing sources still returns DoneNoOp (SkippedNoContext), not an error.
        let skipped = super::automation_runner::run_pre_meeting_briefs_for_event(
            &runtime,
            bad_ai,
            "ev-no-context".into(),
            None,
            None,
            15,
            Some(start_15m_ms),
            AUTOMATIONS_ONLY,
            CancellationToken::new(),
        )
        .unwrap()
        .receive()
        .await
        .unwrap();
        assert_eq!(
            skipped,
            super::automation_runner::PreMeetingBriefRun::DoneNoOp
        );

        runtime.shutdown().await.unwrap();
    });
}

#[test]
fn canceled_or_declined_event_during_brief_generation_leaves_zero_orphan_sessions_or_notes() {
    use crate::meeting::ai::{AiServices, ProviderAdapter, ProviderEvent, Request};
    use futures::StreamExt as _;

    struct MutatingEventProvider {
        runtime: RuntimeHandle,
        sql: Option<(String, Vec<Value>)>,
    }
    impl ProviderAdapter for MutatingEventProvider {
        fn stream(
            &self,
            _request: Request,
        ) -> futures::future::BoxFuture<
            'static,
            desktop_runtime::Result<
                futures::stream::BoxStream<'static, desktop_runtime::Result<ProviderEvent>>,
            >,
        > {
            let runtime = self.runtime.clone();
            let sql = self.sql.clone();
            let reply = r#"{"opener":"Atomic brief","bullets":["Point one"]}"#;
            Box::pin(async move {
                if let Some((query, params)) = sql {
                    execute(&runtime, &query, params).await;
                }
                Ok(futures::stream::iter(vec![Ok(ProviderEvent::Text(reply.to_owned()))]).boxed())
            })
        }
    }

    block_on(async {
        let (_directory, runtime) = start().await;
        execute(
            &runtime,
            "INSERT INTO app_settings(id,value_json) VALUES
                ('automation_pre_meeting_brief_enabled','true'),
                ('automation_pre_meeting_brief_config',?)",
            vec![json!(
                json!(r#"{"leadMinutes":30,"crmProvider":"none"}"#).to_string()
            )],
        )
        .await;
        execute(
            &runtime,
            "INSERT INTO humans(id,name,email) VALUES ('h-ada','Ada Lovelace','ada@acme.com')",
            vec![],
        )
        .await;
        execute(
            &runtime,
            "INSERT INTO sessions(id,title,started_at,created_at) VALUES ('sess-past','Past Sync','2026-10-01T10:00:00Z','2026-10-01T10:00:00Z')",
            vec![],
        )
        .await;
        execute(
            &runtime,
            "INSERT INTO session_documents(id,session_id,kind,body_format,body) VALUES ('doc-past','sess-past','summary','markdown','Agreed on Q4 plan')",
            vec![],
        )
        .await;
        execute(
            &runtime,
            "INSERT INTO session_participants(id,session_id,human_id,display_name,email,source) VALUES ('sp-past','sess-past','h-ada','Ada Lovelace','ada@acme.com','auto')",
            vec![],
        )
        .await;
        execute(
            &runtime,
            "INSERT INTO folders(id,path) VALUES ('f-sales','Sales')",
            vec![],
        )
        .await;
        execute(
            &runtime,
            "INSERT INTO app_settings(id,value_json) VALUES (?,?)",
            vec![
                json!(super::calendar_rules::RULES_ID),
                json!(json!([{"series_id": "series-sales", "folder_path": "Sales"}]).to_string()),
            ],
        )
        .await;

        let now = chrono::Utc::now();
        let start_15m = (now + chrono::Duration::minutes(15))
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let end_15m = (now + chrono::Duration::minutes(45))
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let start_40m = (now + chrono::Duration::minutes(40))
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let start_15m_ms = chrono::DateTime::parse_from_rfc3339(&start_15m)
            .unwrap()
            .timestamp_millis();

        execute(
            &runtime,
            "INSERT INTO events(id,title,started_at,ended_at,is_all_day,recurrence_series_id,participants_json) VALUES
                ('ev-canceled','Canceled Sync',?,?,0,'',?),
                ('ev-declined','Declined Sync',?,?,0,'',?),
                ('ev-rescheduled','Moved Sync',?,?,0,'',?),
                ('ev-atomic-ok','Sales Weekly',?,?,0,'series-sales',?)",
            vec![
                json!(start_15m),
                json!(end_15m),
                json!(r#"[{"name":"Ada Lovelace","email":"ada@acme.com"}]"#),
                json!(start_15m),
                json!(end_15m),
                json!(r#"[{"name":"Ada Lovelace","email":"ada@acme.com"}]"#),
                json!(start_15m),
                json!(end_15m),
                json!(r#"[{"name":"Ada Lovelace","email":"ada@acme.com"}]"#),
                json!(start_15m),
                json!(end_15m),
                json!(r#"[{"name":"Ada Lovelace","email":"ada@acme.com"}]"#),
            ],
        )
        .await;

        let make_ai = |rt: &RuntimeHandle, sql: Option<(String, Vec<Value>)>| {
            let provider_rt = rt.clone();
            Arc::new(
                AiServices::new(
                    rt.clone(),
                    Arc::new(move |_| {
                        let adapter: Arc<dyn ProviderAdapter> = Arc::new(MutatingEventProvider {
                            runtime: provider_rt.clone(),
                            sql: sql.clone(),
                        });
                        Box::pin(async move { Ok(adapter) })
                    }),
                    Arc::new(|_, _, _| Box::pin(async { Ok(json!({})) })),
                    Arc::new(|_| false),
                )
                .unwrap(),
            )
        };

        // 1. Event soft-deleted during generation commits ZERO sessions or documents.
        let ai_canceled = make_ai(
            &runtime,
            Some((
                "UPDATE events SET deleted_at = strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE id = 'ev-canceled'".into(),
                vec![],
            )),
        );
        let canceled = super::automation_runner::run_pre_meeting_briefs_for_event(
            &runtime,
            ai_canceled,
            "ev-canceled".into(),
            None,
            None,
            15,
            Some(start_15m_ms),
            AUTOMATIONS_ONLY,
            CancellationToken::new(),
        )
        .unwrap()
        .receive()
        .await
        .unwrap();
        assert_eq!(
            canceled,
            super::automation_runner::PreMeetingBriefRun::DoneNoOp
        );
        assert_eq!(
            execute(
                &runtime,
                "SELECT id FROM sessions WHERE id <> 'sess-past'",
                vec![]
            )
            .await
            .len(),
            0
        );
        assert_eq!(
            execute(
                &runtime,
                "SELECT id FROM session_documents WHERE id <> 'doc-past'",
                vec![],
            )
            .await
            .len(),
            0
        );

        // 2. Event marked declined during generation commits ZERO sessions or documents.
        let ai_declined = make_ai(
            &runtime,
            Some((
                "UPDATE events SET attendance_json = ? WHERE id = 'ev-declined'".into(),
                vec![json!(json!({"self_status": "declined"}).to_string())],
            )),
        );
        let declined = super::automation_runner::run_pre_meeting_briefs_for_event(
            &runtime,
            ai_declined,
            "ev-declined".into(),
            None,
            None,
            15,
            Some(start_15m_ms),
            AUTOMATIONS_ONLY,
            CancellationToken::new(),
        )
        .unwrap()
        .receive()
        .await
        .unwrap();
        assert_eq!(
            declined,
            super::automation_runner::PreMeetingBriefRun::DoneNoOp
        );
        assert_eq!(
            execute(
                &runtime,
                "SELECT id FROM sessions WHERE id <> 'sess-past'",
                vec![]
            )
            .await
            .len(),
            0
        );

        // 3. Event rescheduled during generation returns RetryLater and commits ZERO sessions or documents.
        let ai_rescheduled = make_ai(
            &runtime,
            Some((
                "UPDATE events SET started_at = ? WHERE id = 'ev-rescheduled'".into(),
                vec![json!(start_40m)],
            )),
        );
        let rescheduled = super::automation_runner::run_pre_meeting_briefs_for_event(
            &runtime,
            ai_rescheduled,
            "ev-rescheduled".into(),
            None,
            None,
            15,
            Some(start_15m_ms),
            AUTOMATIONS_ONLY,
            CancellationToken::new(),
        )
        .unwrap()
        .receive()
        .await
        .unwrap();
        assert_eq!(
            rescheduled,
            super::automation_runner::PreMeetingBriefRun::RetryLater
        );
        assert_eq!(
            execute(
                &runtime,
                "SELECT id FROM sessions WHERE id <> 'sess-past'",
                vec![]
            )
            .await
            .len(),
            0
        );

        // 4. Valid event atomically creates the session with brief body, series folder, and participants.
        let ai_ok = make_ai(&runtime, None);
        let written = super::automation_runner::run_pre_meeting_briefs_for_event(
            &runtime,
            ai_ok,
            "ev-atomic-ok".into(),
            None,
            None,
            15,
            Some(start_15m_ms),
            AUTOMATIONS_ONLY,
            CancellationToken::new(),
        )
        .unwrap()
        .receive()
        .await
        .unwrap();
        assert_eq!(
            written,
            super::automation_runner::PreMeetingBriefRun::Written
        );
        let created = execute(
            &runtime,
            "SELECT s.id, s.folder_path, d.body
             FROM sessions s JOIN session_documents d ON d.session_id = s.id
             WHERE s.event_id = 'ev-atomic-ok' AND d.kind = 'note'",
            vec![],
        )
        .await;
        assert_eq!(created.len(), 1);
        assert_eq!(created[0]["folder_path"], "Sales");
        assert!(
            created[0]["body"]
                .as_str()
                .unwrap()
                .contains("Atomic brief")
        );
        let participants = execute(
            &runtime,
            "SELECT email FROM session_participants WHERE session_id = ?",
            vec![created[0]["id"].clone()],
        )
        .await;
        assert_eq!(participants.len(), 1);
        assert_eq!(participants[0]["email"], "ada@acme.com");

        runtime.shutdown().await.unwrap();
    });
}

#[test]
fn slack_notion_and_linear_starters_release_reservation_on_pre_dispatch_token_failure() {
    block_on(async {
        let (_directory, runtime) = start().await;
        let create_note_with_summary = |rt: &RuntimeHandle, doc_id: &'static str| {
            let rt = rt.clone();
            async move {
                let session = rt
                    .create_note(format!("Starter Retry {doc_id}").into())
                    .unwrap()
                    .receive()
                    .await
                    .unwrap()
                    .summary
                    .id;
                execute(
                    &rt,
                    "INSERT INTO session_documents(id,session_id,kind,body_format,body) VALUES (?,?,'summary','markdown','Summary text')",
                    vec![json!(doc_id), json!(session.0)],
                )
                .await;
                session
            }
        };
        let fail_after = |address: &str, succeed_count: usize| {
            let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            super::automation_runner::AutomationClient::with_token_provider(
                address,
                std::sync::Arc::new(move || {
                    let n = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Box::pin(async move {
                        if n < succeed_count {
                            Ok(std::sync::Arc::<str>::from("fixture-token"))
                        } else {
                            Err(desktop_runtime::ServiceError::Failed(
                                "Token lease failed".into(),
                            ))
                        }
                    })
                }),
                "me@anarlog.com".into(),
            )
            .unwrap()
        };

        // 1. Slack starter: token failure before POST releases reservation; retry succeeds.
        execute(
            &runtime,
            "INSERT OR REPLACE INTO app_settings(id,value_json) VALUES
                ('automation_slack_recap_enabled','true'),
                ('automation_slack_recap_channel',?)",
            vec![json!(json!(r#"{"id":"C1","name":"eng"}"#).to_string())],
        )
        .await;
        let slack_session = create_note_with_summary(&runtime, "sum-slack-retry").await;
        let failed = super::automation_runner::run_starters(
            &runtime,
            super::automation_runner::Trigger::NoteEnhanced,
            slack_session.clone(),
            Some(fail_after("http://127.0.0.1:9", 0)),
        )
        .unwrap()
        .receive()
        .await
        .unwrap();
        assert!(failed[0].contains("Token lease failed"), "{failed:?}");
        let (address, worker) = provider_fixture(vec![(
            "/messenger/slack/messages",
            200,
            json!({"ok": true}),
        )]);
        let healthy = super::automation_runner::AutomationClient::new(
            &address,
            "fixture-token".into(),
            "me@anarlog.com".into(),
        )
        .unwrap();
        let retried = super::automation_runner::run_starters(
            &runtime,
            super::automation_runner::Trigger::NoteEnhanced,
            slack_session,
            Some(healthy),
        )
        .unwrap()
        .receive()
        .await
        .unwrap();
        worker.join().unwrap();
        assert_eq!(retried, ["#eng"]);

        // Post-dispatch 500 retains the Slack reservation so a retry skips the note.
        let slack_err_session = create_note_with_summary(&runtime, "sum-slack-err").await;
        let (address, worker) = provider_fixture(vec![(
            "/messenger/slack/messages",
            500,
            json!({"error": "upstream"}),
        )]);
        let healthy = super::automation_runner::AutomationClient::new(
            &address,
            "fixture-token".into(),
            "me@anarlog.com".into(),
        )
        .unwrap();
        let err_msgs = super::automation_runner::run_starters(
            &runtime,
            super::automation_runner::Trigger::NoteEnhanced,
            slack_err_session.clone(),
            Some(healthy),
        )
        .unwrap()
        .receive()
        .await
        .unwrap();
        worker.join().unwrap();
        assert!(err_msgs[0].contains("HTTP 500"), "{err_msgs:?}");
        assert!(
            super::automation_runner::run_starters(
                &runtime,
                super::automation_runner::Trigger::NoteEnhanced,
                slack_err_session,
                None,
            )
            .unwrap()
            .receive()
            .await
            .unwrap()
            .is_empty(),
            "post-dispatch failure must keep starter reservation"
        );

        // 2. Notion starter: connection lookup succeeds, then token failure before POST releases
        // reservation so retry succeeds.
        execute(
            &runtime,
            "INSERT OR REPLACE INTO app_settings(id,value_json) VALUES
                ('automation_slack_recap_enabled','false'),
                ('automation_notion_update_enabled','true'),
                ('automation_notion_update_page',?)",
            vec![json!(json!(r#"{"id":"P1","name":"Weekly"}"#).to_string())],
        )
        .await;
        let notion_connections = json!({
            "connections": [{"integration_id": "notion", "connection_id": "notion-conn-1", "status": "connected"}]
        });
        let notion_session = create_note_with_summary(&runtime, "sum-notion-retry").await;
        let (address, worker) = provider_fixture(vec![(
            "/nango/connections",
            200,
            notion_connections.clone(),
        )]);
        let failed = super::automation_runner::run_starters(
            &runtime,
            super::automation_runner::Trigger::NoteEnhanced,
            notion_session.clone(),
            Some(fail_after(&address, 1)),
        )
        .unwrap()
        .receive()
        .await
        .unwrap();
        worker.join().unwrap();
        assert!(failed[0].contains("Token lease failed"), "{failed:?}");
        let (address, worker) = provider_fixture(vec![
            ("/nango/connections", 200, notion_connections),
            ("/notion/append-update", 200, json!({"ok": true})),
        ]);
        let healthy = super::automation_runner::AutomationClient::new(
            &address,
            "fixture-token".into(),
            "me@anarlog.com".into(),
        )
        .unwrap();
        let retried = super::automation_runner::run_starters(
            &runtime,
            super::automation_runner::Trigger::NoteEnhanced,
            notion_session,
            Some(healthy),
        )
        .unwrap()
        .receive()
        .await
        .unwrap();
        worker.join().unwrap();
        assert_eq!(retried, ["Weekly"]);

        // 3. Linear starter: token failure before first issue releases reservation; token failure
        // after the first issue succeeds retains reservation to avoid duplicate issues.
        execute(
            &runtime,
            "INSERT OR REPLACE INTO app_settings(id,value_json) VALUES
                ('automation_notion_update_enabled','false'),
                ('automation_linear_issues_enabled','true'),
                ('automation_linear_issues_team',?)",
            vec![json!(json!(r#"{"id":"T1","name":"Eng"}"#).to_string())],
        )
        .await;
        let linear_connections = json!({
            "connections": [{"integration_id": "linear", "connection_id": "lin-conn-1", "status": "connected"}]
        });
        let linear_retry_session = create_note_with_summary(&runtime, "sum-linear-retry").await;
        execute(
            &runtime,
            "INSERT INTO action_items(id,session_id,text) VALUES ('ai-lin-1',?,'Ship fix'),('ai-lin-2',?,'Add test')",
            vec![json!(linear_retry_session.0), json!(linear_retry_session.0)],
        )
        .await;
        let (address, worker) = provider_fixture(vec![(
            "/nango/connections",
            200,
            linear_connections.clone(),
        )]);
        let failed = super::automation_runner::run_starters(
            &runtime,
            super::automation_runner::Trigger::NoteEnhanced,
            linear_retry_session.clone(),
            Some(fail_after(&address, 1)),
        )
        .unwrap()
        .receive()
        .await
        .unwrap();
        worker.join().unwrap();
        assert!(failed[0].contains("Token lease failed"), "{failed:?}");
        let (address, worker) = provider_fixture(vec![
            ("/nango/connections", 200, linear_connections.clone()),
            ("/ticket/linear/create-issue", 200, json!({"id": "ISS-1"})),
            ("/ticket/linear/create-issue", 200, json!({"id": "ISS-2"})),
        ]);
        let healthy = super::automation_runner::AutomationClient::new(
            &address,
            "fixture-token".into(),
            "me@anarlog.com".into(),
        )
        .unwrap();
        let retried = super::automation_runner::run_starters(
            &runtime,
            super::automation_runner::Trigger::NoteEnhanced,
            linear_retry_session,
            Some(healthy),
        )
        .unwrap()
        .receive()
        .await
        .unwrap();
        worker.join().unwrap();
        assert_eq!(retried, ["2 issues in Eng"]);

        // Partial Linear write: connection + issue 1 succeed, token fails before issue 2 ->
        // reservation stays in place so later runs skip instead of duplicating issue 1.
        let linear_partial_session = create_note_with_summary(&runtime, "sum-linear-partial").await;
        execute(
            &runtime,
            "INSERT INTO action_items(id,session_id,text) VALUES ('ai-lin-3',?,'Issue one'),('ai-lin-4',?,'Issue two')",
            vec![json!(linear_partial_session.0), json!(linear_partial_session.0)],
        )
        .await;
        let (address, worker) = provider_fixture(vec![
            ("/nango/connections", 200, linear_connections),
            ("/ticket/linear/create-issue", 200, json!({"id": "ISS-3"})),
        ]);
        let partial = super::automation_runner::run_starters(
            &runtime,
            super::automation_runner::Trigger::NoteEnhanced,
            linear_partial_session.clone(),
            Some(fail_after(&address, 2)),
        )
        .unwrap()
        .receive()
        .await
        .unwrap();
        worker.join().unwrap();
        assert!(
            partial[0].contains("after creating 1 of 2 Linear issues"),
            "{partial:?}"
        );
        assert!(
            super::automation_runner::run_starters(
                &runtime,
                super::automation_runner::Trigger::NoteEnhanced,
                linear_partial_session,
                None,
            )
            .unwrap()
            .receive()
            .await
            .unwrap()
            .is_empty(),
            "partial Linear write must keep starter reservation"
        );

        runtime.shutdown().await.unwrap();
    });
}

#[test]
fn recreated_calendar_event_uses_current_attendees_for_crm_brief_enrichment() {
    use futures::StreamExt;
    use std::sync::{Arc, Mutex};

    use crate::meeting::ai::{AiServices, Part, ProviderAdapter, ProviderEvent, Request};

    struct PromptCapturingAi {
        prompts: Arc<Mutex<Vec<String>>>,
    }
    impl ProviderAdapter for PromptCapturingAi {
        fn stream(
            &self,
            request: Request,
        ) -> futures::future::BoxFuture<
            'static,
            desktop_runtime::Result<
                futures::stream::BoxStream<'static, desktop_runtime::Result<ProviderEvent>>,
            >,
        > {
            let combined = request
                .messages
                .into_iter()
                .flat_map(|message| message.parts)
                .filter_map(|part| match part {
                    Part::Text { text } => Some(text),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n");
            self.prompts.lock().unwrap().push(combined);
            let reply =
                r#"{"opener":"Prepared brief for Grace","bullets":["Enterprise expansion"]}"#;
            Box::pin(async move {
                Ok(futures::stream::iter(vec![Ok(ProviderEvent::Text(reply.to_owned()))]).boxed())
            })
        }
    }

    block_on(async {
        let (_directory, runtime) = start().await;
        execute(
            &runtime,
            "INSERT INTO app_settings(id,value_json) VALUES
                ('automation_pre_meeting_brief_enabled','true'),
                ('automation_pre_meeting_brief_config',?)",
            vec![json!(
                json!(r#"{"leadMinutes":30,"crmProvider":"hubspot"}"#).to_string()
            )],
        )
        .await;

        let now = chrono::Utc::now();
        let start_15m = (now + chrono::Duration::minutes(15))
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let end_15m = (now + chrono::Duration::minutes(45))
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let start_15m_ms = chrono::DateTime::parse_from_rfc3339(&start_15m)
            .unwrap()
            .timestamp_millis();

        // Simulate calendar reconnect: old local calendar + event soft-deleted, new local calendar
        // + event recreated with the same stable provider calendar/event IDs and updated attendee.
        execute(
            &runtime,
            "INSERT INTO calendars(id,tracking_id_calendar,name,provider,enabled,deleted_at) VALUES
                ('cal-old','primary@acme.com','Work','google',1,'2026-12-01T00:00:00Z'),
                ('cal-new','primary@acme.com','Work','google',1,NULL)",
            vec![],
        )
        .await;
        execute(
            &runtime,
            "INSERT INTO events(id,calendar_id,tracking_id_event,provider,title,started_at,ended_at,is_all_day,participants_json,deleted_at) VALUES
                ('ev-old','cal-old','g-evt-123','google','Account Review',?,?,0,?,'2026-12-01T00:00:00Z'),
                ('ev-recreated','cal-new','g-evt-123','google','Account Review (Updated)',?,?,0,?,NULL)",
            vec![
                json!(start_15m),
                json!(end_15m),
                json!(r#"[{"name":"Stale Attendee","email":"stale@acme.com"}]"#),
                json!(start_15m),
                json!(end_15m),
                json!(r#"[{"name":"Grace Hopper","email":"grace@acme.com"}]"#),
            ],
        )
        .await;
        let stale_event_json = json!({
            "tracking_id": "g-evt-123",
            "calendar_id": "cal-old",
            "tracking_id_calendar": "primary@acme.com",
            "title": "Account Review",
            "started_at": start_15m,
            "ended_at": end_15m,
            "is_all_day": false,
        })
        .to_string();
        execute(
            &runtime,
            "INSERT INTO sessions(id,title,started_at,ended_at,event_id,external_event_id,external_provider,event_json) VALUES
                ('sess-reconnect','Account Review',?,?,'ev-old','g-evt-123','google',?)",
            vec![json!(start_15m), json!(end_15m), json!(stale_event_json)],
        )
        .await;
        execute(
            &runtime,
            "INSERT INTO humans(id,name,email) VALUES ('h-stale','Stale Attendee','stale@acme.com')",
            vec![],
        )
        .await;
        execute(
            &runtime,
            "INSERT INTO session_participants(id,session_id,human_id,display_name,email,source) VALUES
                ('sp-stale','sess-reconnect','h-stale','Stale Attendee','stale@acme.com','auto')",
            vec![],
        )
        .await;

        let (address, worker) = provider_fixture(vec![
            (
                "/nango/connections",
                200,
                json!({
                    "connections": [{
                        "integration_id": "hubspot",
                        "connection_id": "hs-conn-1",
                        "status": "connected"
                    }]
                }),
            ),
            (
                "/crm/contact-context",
                200,
                json!({
                    "contact": {
                        "id": "hs-grace",
                        "name": "Grace Hopper",
                        "email": "grace@acme.com",
                        "company_name": "Navy Computing"
                    },
                    "deals": [{
                        "name": "Compiler Expansion",
                        "stage": "Proposal",
                        "amount": "$120,000"
                    }],
                    "notes": []
                }),
            ),
        ]);
        let client = super::automation_runner::AutomationClient::new(
            &address,
            "fixture-token".into(),
            "me@anarlog.com".into(),
        )
        .unwrap();

        let prompts = Arc::new(Mutex::new(Vec::new()));
        let prompts_hook = prompts.clone();
        let ai = Arc::new(
            AiServices::new(
                runtime.clone(),
                Arc::new(move |_| {
                    let adapter: Arc<dyn ProviderAdapter> = Arc::new(PromptCapturingAi {
                        prompts: prompts_hook.clone(),
                    });
                    Box::pin(async move { Ok(adapter) })
                }),
                Arc::new(|_, _, _| Box::pin(async { Ok(json!({})) })),
                Arc::new(|_| false),
            )
            .unwrap(),
        );

        let outcome = super::automation_runner::run_pre_meeting_briefs_for_event(
            &runtime,
            ai,
            "ev-recreated".into(),
            None,
            Some(client),
            15,
            Some(start_15m_ms),
            AUTOMATIONS_ONLY,
            CancellationToken::new(),
        )
        .unwrap()
        .receive()
        .await
        .unwrap();
        assert_eq!(
            outcome,
            super::automation_runner::PreMeetingBriefRun::Written
        );

        let recorded_bodies = worker.join().unwrap();
        assert_eq!(recorded_bodies.len(), 2);
        assert_eq!(
            recorded_bodies[1]["email"], "grace@acme.com",
            "CRM enrichment must query the recreated event's current attendee, not stale session participants: {recorded_bodies:?}"
        );
        let captured = prompts.lock().unwrap().clone();
        assert_eq!(captured.len(), 1);
        assert!(
            captured[0].contains("Compiler Expansion"),
            "prompt should include CRM deal for Grace Hopper: {}",
            captured[0]
        );
        assert!(
            !captured[0].contains("stale@acme.com"),
            "prompt should not use stale attendee from deleted event: {}",
            captured[0]
        );

        // Brief must be persisted into the existing resolved session without creating an orphan.
        let sessions = execute(&runtime, "SELECT id FROM sessions", vec![]).await;
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0]["id"], "sess-reconnect");
        let docs = execute(
            &runtime,
            "SELECT body FROM session_documents WHERE session_id = 'sess-reconnect' AND kind = 'note'",
            vec![],
        )
        .await;
        assert_eq!(docs.len(), 1);
        assert!(
            docs[0]["body"]
                .as_str()
                .unwrap()
                .contains("Prepared brief for Grace")
        );

        runtime.shutdown().await.unwrap();
    });
}

#[test]
fn cancelled_brief_commit_or_save_while_queued_writes_zero_sessions_or_notes() {
    block_on(async {
        let (_directory, runtime) = start().await;
        let now = chrono::Utc::now();
        let start_15m = (now + chrono::Duration::minutes(15))
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let end_15m = (now + chrono::Duration::minutes(45))
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let start_15m_ms = chrono::DateTime::parse_from_rfc3339(&start_15m)
            .unwrap()
            .timestamp_millis();

        execute(
            &runtime,
            "INSERT INTO events(id,title,started_at,ended_at,is_all_day,participants_json) VALUES
                ('ev-cancel-queued','Queued Cancel',?,?,0,?),
                ('ev-cancel-pretx','PreTx Cancel',?,?,0,?),
                ('ev-cancel-existing','Existing Cancel',?,?,0,?)",
            vec![
                json!(start_15m),
                json!(end_15m),
                json!(r#"[{"name":"Ada","email":"ada@acme.com"}]"#),
                json!(start_15m),
                json!(end_15m),
                json!(r#"[{"name":"Ada","email":"ada@acme.com"}]"#),
                json!(start_15m),
                json!(end_15m),
                json!(r#"[{"name":"Ada","email":"ada@acme.com"}]"#),
            ],
        )
        .await;

        let brief_body = r#"{"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"Cancelled brief"}]}]}"#;

        // 1. Cancel `commit_scheduled_brief_for_event` while queued behind an active DB job.
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let blocker = runtime
            .submit(move |_| async move {
                let _ = entered_tx.send(());
                let _ = release_rx.await;
                Ok(())
            })
            .unwrap();
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        let cancel_queued = CancellationToken::new();
        let queued_commit = super::calendar::commit_scheduled_brief_for_event(
            &runtime,
            "ev-cancel-queued".into(),
            None,
            Some(start_15m_ms),
            brief_body.to_owned(),
            cancel_queued.clone(),
        )
        .unwrap();
        cancel_queued.cancel();
        release_tx.send(()).unwrap();
        blocker.receive().await.unwrap();
        assert!(matches!(
            queued_commit.receive().await,
            Err(ServiceError::Cancelled)
        ));
        assert!(
            execute(&runtime, "SELECT id FROM sessions", vec![])
                .await
                .is_empty()
        );
        assert!(
            execute(&runtime, "SELECT id FROM session_documents", vec![])
                .await
                .is_empty()
        );

        // 2. Cancel `commit_scheduled_brief_for_event` after event/folder reads, right before the write transaction.
        let (paused_rx, resume_tx, _guard) =
            super::calendar::pause_before_brief_commit_for_test("ev-cancel-pretx".into());
        let cancel_pretx = CancellationToken::new();
        let pretx_commit = super::calendar::commit_scheduled_brief_for_event(
            &runtime,
            "ev-cancel-pretx".into(),
            None,
            Some(start_15m_ms),
            brief_body.to_owned(),
            cancel_pretx.clone(),
        )
        .unwrap();
        paused_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        cancel_pretx.cancel();
        resume_tx.send(()).unwrap();
        assert!(matches!(
            pretx_commit.receive().await,
            Err(ServiceError::Cancelled)
        ));
        assert!(
            execute(&runtime, "SELECT id FROM sessions", vec![])
                .await
                .is_empty()
        );

        // 3. Cancel `save_brief_if_empty` while queued behind an active DB job on an existing empty note.
        let existing = super::calendar::open_event(&runtime, "ev-cancel-existing".into(), None)
            .unwrap()
            .receive()
            .await
            .unwrap();
        let open = runtime
            .open_session(existing.clone(), CancellationToken::new())
            .unwrap()
            .receive()
            .await
            .unwrap();
        let base = open.note.unwrap();

        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let blocker = runtime
            .submit(move |_| async move {
                let _ = entered_tx.send(());
                let _ = release_rx.await;
                Ok(())
            })
            .unwrap();
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        let cancel_save = CancellationToken::new();
        let admitted = runtime.metrics().accepted;
        let save_handle = {
            let runtime = runtime.clone();
            let session = existing.clone();
            let cancel = cancel_save.clone();
            let body = brief_body.to_owned();
            std::thread::spawn(move || {
                block_on(super::open_note::brief::save_brief_if_empty(
                    &runtime,
                    session,
                    Some("ev-cancel-existing"),
                    base,
                    body,
                    Some(start_15m_ms),
                    &cancel,
                ))
            })
        };
        crate::test_support::block_until("the save to queue behind the blocker", || {
            runtime.metrics().accepted > admitted
        });
        cancel_save.cancel();
        release_tx.send(()).unwrap();
        blocker.receive().await.unwrap();
        assert!(matches!(
            save_handle.join().unwrap(),
            Err(ServiceError::Cancelled)
        ));
        let docs = execute(
            &runtime,
            "SELECT body FROM session_documents WHERE session_id = ? AND kind = 'note'",
            vec![json!(existing.0)],
        )
        .await;
        assert_eq!(docs.len(), 1);
        assert!(super::open_note::brief::is_empty_memo_body(
            docs[0]["body"].as_str().unwrap(),
            "prosemirror_json",
        ));

        runtime.shutdown().await.unwrap();
    });
}

#[test]
fn scheduled_brief_sql_deadline_guard_aborts_write_after_meeting_start() {
    block_on(async {
        let (_directory, runtime) = start().await;
        let now = chrono::Utc::now();
        let future_start = (now + chrono::Duration::minutes(15))
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let future_end = (now + chrono::Duration::minutes(45))
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let future_start_ms = chrono::DateTime::parse_from_rfc3339(&future_start)
            .unwrap()
            .timestamp_millis();

        execute(
            &runtime,
            "INSERT INTO events(id,title,started_at,ended_at,is_all_day,participants_json) VALUES
                ('ev-deadline-new','Deadline New',?,?,0,?),
                ('ev-deadline-existing','Deadline Existing',?,?,0,?),
                ('ev-deadline-future','Deadline Future',?,?,0,?)",
            vec![
                json!(future_start),
                json!(future_end),
                json!(r#"[{"name":"Ada","email":"ada@acme.com"}]"#),
                json!(future_start),
                json!(future_end),
                json!(r#"[{"name":"Ada","email":"ada@acme.com"}]"#),
                json!(future_start),
                json!(future_end),
                json!(r#"[{"name":"Ada","email":"ada@acme.com"}]"#),
            ],
        )
        .await;

        let brief_body = r#"{"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"Timely brief"}]}]}"#;

        // 1. New-session path: set a 1.5s deadline right before commit, pause AFTER pre-transaction
        // checks pass, let real wall clock pass `started_at`, then resume — SQLite's live clock
        // guard must reject the write atomically.
        let soon_start = (chrono::Utc::now() + chrono::Duration::milliseconds(1500))
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let soon_start_ms = chrono::DateTime::parse_from_rfc3339(&soon_start)
            .unwrap()
            .timestamp_millis();
        execute(
            &runtime,
            "UPDATE events SET started_at = ? WHERE id = 'ev-deadline-new'",
            vec![json!(soon_start)],
        )
        .await;
        let (paused_rx, resume_tx, _commit_guard) =
            super::calendar::pause_before_brief_commit_for_test("ev-deadline-new".into());
        let commit = super::calendar::commit_scheduled_brief_for_event(
            &runtime,
            "ev-deadline-new".into(),
            None,
            Some(soon_start_ms),
            brief_body.to_owned(),
            CancellationToken::new(),
        )
        .unwrap();
        paused_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        // The brief expires by the wall clock, so let its start pass while the commit is paused.
        while chrono::Utc::now().timestamp_millis() <= soon_start_ms + 30 {
            std::thread::sleep(Duration::from_millis(10));
        }
        resume_tx.send(()).unwrap();
        assert_eq!(
            commit.receive().await.unwrap(),
            super::calendar::AtomicBriefCommit::SkippedExpired
        );
        assert!(
            execute(
                &runtime,
                "SELECT id FROM sessions WHERE event_id = 'ev-deadline-new'",
                vec![]
            )
            .await
            .is_empty()
        );

        // 2. Existing-session path (`save_brief_if_empty`): open the session first, then set a
        // fresh 1.5s deadline immediately before `save_brief_if_empty`, pause right before the
        // guarded SQL write, let wall clock pass, then resume.
        let existing = super::calendar::open_event(&runtime, "ev-deadline-existing".into(), None)
            .unwrap()
            .receive()
            .await
            .unwrap();
        let open = runtime
            .open_session(existing.clone(), CancellationToken::new())
            .unwrap()
            .receive()
            .await
            .unwrap();
        let base = open.note.unwrap();

        let existing_soon = (chrono::Utc::now() + chrono::Duration::milliseconds(1500))
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let existing_soon_ms = chrono::DateTime::parse_from_rfc3339(&existing_soon)
            .unwrap()
            .timestamp_millis();
        execute(
            &runtime,
            "UPDATE events SET started_at = ? WHERE id = 'ev-deadline-existing'",
            vec![json!(existing_soon)],
        )
        .await;

        let (save_paused_rx, save_resume_tx, _save_guard) =
            super::open_note::brief::pause_before_brief_save_for_test(existing.clone());
        let save_handle = {
            let runtime = runtime.clone();
            let session = existing.clone();
            let body = brief_body.to_owned();
            std::thread::spawn(move || {
                block_on(super::open_note::brief::save_brief_if_empty(
                    &runtime,
                    session,
                    Some("ev-deadline-existing"),
                    base,
                    body,
                    Some(existing_soon_ms),
                    &CancellationToken::new(),
                ))
            })
        };
        save_paused_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        // The brief expires by the wall clock, so let its start pass while the save is paused.
        while chrono::Utc::now().timestamp_millis() <= existing_soon_ms + 30 {
            std::thread::sleep(Duration::from_millis(10));
        }
        save_resume_tx.send(()).unwrap();
        assert_eq!(
            save_handle.join().unwrap().unwrap(),
            super::open_note::brief::BriefOutcome::SkippedExpired
        );
        let docs = execute(
            &runtime,
            "SELECT body FROM session_documents WHERE session_id = ? AND kind = 'note'",
            vec![json!(existing.0)],
        )
        .await;
        assert_eq!(docs.len(), 1);
        assert!(super::open_note::brief::is_empty_memo_body(
            docs[0]["body"].as_str().unwrap(),
            "prosemirror_json",
        ));

        // 3. Unchanged future event still commits cleanly.
        let committed = super::calendar::commit_scheduled_brief_for_event(
            &runtime,
            "ev-deadline-future".into(),
            None,
            Some(future_start_ms),
            brief_body.to_owned(),
            CancellationToken::new(),
        )
        .unwrap()
        .receive()
        .await
        .unwrap();
        let super::calendar::AtomicBriefCommit::Written(created_session) = committed else {
            panic!("expected Written for future event, got {committed:?}");
        };
        let future_docs = execute(
            &runtime,
            "SELECT body FROM session_documents WHERE session_id = ? AND kind = 'note'",
            vec![json!(created_session.0)],
        )
        .await;
        assert_eq!(future_docs.len(), 1);
        assert!(
            future_docs[0]["body"]
                .as_str()
                .unwrap()
                .contains("Timely brief")
        );

        runtime.shutdown().await.unwrap();
    });
}

#[test]
fn selecting_a_template_for_a_note_keeps_its_memo() {
    block_on(async {
        let (_directory, runtime) = start().await;
        let template = templates::create(&runtime)
            .unwrap()
            .receive()
            .await
            .unwrap();
        execute(
            &runtime,
            "INSERT INTO sessions(id,title) VALUES ('imported','Imported')",
            vec![],
        )
        .await;
        execute(&runtime,"INSERT INTO session_documents(id,session_id,body) VALUES ('imported-document','imported','original')",vec![]).await;
        super::notes::select_template(
            &runtime,
            desktop_runtime::SessionId("imported".into()),
            template.clone(),
        )
        .unwrap()
        .receive()
        .await
        .unwrap();
        let memo = execute(
            &runtime,
            "SELECT template_id,body FROM session_documents WHERE id='imported-document'",
            vec![],
        )
        .await;
        assert_eq!(memo[0]["template_id"], template.as_ref());
        assert_eq!(memo[0]["body"], "original");
        runtime.shutdown().await.unwrap();
    });
}

#[test]
fn folders_and_note_commands_move_nested_paths_and_soft_delete_related_rows() {
    block_on(async {
        let (directory, runtime) = start().await;
        folders::create(&runtime, "Clients/日本".into())
            .unwrap()
            .receive()
            .await
            .unwrap();
        execute(&runtime,"INSERT INTO sessions(id,title,folder_path) VALUES ('one','One','Clients/日本'),('two','Two','Clients/日本/sub')",vec![]).await;
        execute(
            &runtime,
            "INSERT INTO folders(id,path) VALUES ('nested','Clients/日本/sub')",
            vec![],
        )
        .await;
        folders::rename(
            &runtime,
            "Clients/日本".into(),
            "Projects/日本".into(),
            None,
        )
        .unwrap()
        .receive()
        .await
        .unwrap();
        let rows = execute(
            &runtime,
            "SELECT folder_path FROM sessions ORDER BY id",
            vec![],
        )
        .await;
        assert_eq!(rows[0]["folder_path"], "Projects/日本");
        assert_eq!(rows[1]["folder_path"], "Projects/日本/sub");
        assert!(
            directory
                .path()
                .join("vault/sessions/Projects/日本")
                .exists()
        );
        notes::dispatch(
            &runtime,
            NoteCommand::Move {
                ids: vec![SessionId("one".into())].into(),
                folder: "".into(),
            },
        )
        .unwrap()
        .receive()
        .await
        .unwrap();
        assert_eq!(
            execute(
                &runtime,
                "SELECT folder_path FROM sessions WHERE id='one'",
                vec![]
            )
            .await[0]["folder_path"],
            ""
        );
        execute(&runtime,"INSERT INTO session_documents(id,session_id,body) VALUES ('two','two','{\"type\":\"doc\",\"content\":[]}')",vec![]).await;
        undo_delete::soft_delete(
            &runtime,
            SessionId("two".into()),
            "2026-11-17T00:00:00.000Z".into(),
        )
        .unwrap()
        .receive()
        .await
        .unwrap();
        assert!(
            !execute(
                &runtime,
                "SELECT deleted_at FROM session_documents WHERE id='two'",
                vec![]
            )
            .await[0]["deleted_at"]
                .is_null()
        );
        folders::delete(&runtime, "Projects/日本".into(), None)
            .unwrap()
            .receive()
            .await
            .unwrap();
        assert!(
            execute(
                &runtime,
                "SELECT id FROM folders WHERE path LIKE 'Projects/日本%' AND deleted_at IS NULL",
                vec![]
            )
            .await
            .is_empty()
        );
        runtime.shutdown().await.unwrap();
    });
}

#[test]
fn undoing_a_delete_restores_only_its_tombstoned_rows_and_keeps_the_event_hidden() {
    block_on(async {
        let (_directory, runtime) = start().await;
        execute(
            &runtime,
            "INSERT INTO sessions(id,title,event_json) VALUES ('note','Standup','{\"tracking_id\":\"evt-1\"}')",
            vec![],
        )
        .await;
        execute(&runtime, "INSERT INTO session_documents(id,session_id,body,deleted_at) VALUES ('live','note','{}',NULL),('earlier','note','{}','2020-01-01T00:00:00.000Z')", vec![]).await;
        let id = || SessionId("note".into());
        let tombstone: Arc<str> = "2026-11-17T00:00:00.000Z".into();
        let delete = || undo_delete::soft_delete(&runtime, id(), tombstone.clone());
        assert_eq!(
            delete().unwrap().receive().await.unwrap().as_deref(),
            Some("Standup")
        );
        assert_eq!(delete().unwrap().receive().await.unwrap(), None);
        let ignored = execute(
            &runtime,
            "SELECT value_json FROM app_settings WHERE id='ignored_events'",
            vec![],
        )
        .await;
        assert!(ignored[0]["value_json"].as_str().unwrap().contains("evt-1"));
        assert!(
            undo_delete::restore(&runtime, id(), "2026-11-16T00:00:00.000Z".into())
                .unwrap()
                .receive()
                .await
                .is_err()
        );
        undo_delete::restore(&runtime, id(), tombstone.clone())
            .unwrap()
            .receive()
            .await
            .unwrap();
        let rows = execute(
            &runtime,
            "SELECT id, deleted_at FROM session_documents ORDER BY id",
            vec![],
        )
        .await;
        assert_eq!(rows[0]["deleted_at"], "2020-01-01T00:00:00.000Z");
        assert!(rows[1]["deleted_at"].is_null());
        assert_eq!(
            execute(&runtime, "SELECT deleted_at FROM sessions", vec![]).await[0]["deleted_at"],
            Value::Null
        );
        runtime.shutdown().await.unwrap();
    });
}

#[test]
fn folder_route_creates_renames_updates_and_deletes_paths_with_their_series_rules() {
    block_on(async {
        let (directory, runtime) = start().await;
        for _ in 0..2 {
            let path = folders::create(&runtime, " Clients ".into())
                .unwrap()
                .receive()
                .await
                .unwrap();
            assert_eq!(path.as_ref(), "Clients");
        }
        assert!(directory.path().join("vault/sessions/Clients").exists());
        execute(
            &runtime,
            "INSERT INTO sessions(id,title,folder_path) VALUES ('note','Kept','Clients/Sub')",
            vec![],
        )
        .await;
        let rows = execute(&runtime, folders::LIBRARY_SQL, vec![]).await;
        assert_eq!(
            folders::decode_library(&rows).paths.as_slice(),
            [Arc::<str>::from("Clients"), Arc::from("Clients/Sub")]
        );
        // Recurring meetings filed into a renamed folder (or below it) follow it; deleting the
        // folder drops their rules so a new folder of the old name does not inherit them.
        execute(
            &runtime,
            "INSERT INTO app_settings(id,value_json) VALUES ('auto_add_series_folders',?)",
            vec![json!(
                json!([
                    {"series_id": "sub", "folder_path": "Clients/Sub"},
                    {"series_id": "deep", "folder_path": "Clients/Sub/Deep"},
                    {"series_id": "sibling", "folder_path": "Clients/Subway"},
                    {"series_id": "other", "folder_path": "Other"},
                ])
                .to_string()
            )],
        )
        .await;
        let series_rules = || async {
            let rows = execute(&runtime, super::calendar_rules::QUERY, vec![]).await;
            let mut rules = super::calendar_rules::SeriesRules::from_rows(&rows)
                .folders
                .into_iter()
                .map(|(series, folder)| (series.to_string(), folder.to_string()))
                .collect::<Vec<_>>();
            rules.sort();
            rules
        };
        // A path only notes reference gains catalog rows when renamed.
        let renamed = folders::rename(
            &runtime,
            "Clients/Sub".into(),
            "Clients/Renamed".into(),
            None,
        )
        .unwrap()
        .receive()
        .await
        .unwrap();
        assert_eq!(renamed.as_ref(), "Clients/Renamed");
        assert_eq!(
            execute(
                &runtime,
                "SELECT folder_path FROM sessions WHERE id='note'",
                vec![]
            )
            .await[0]["folder_path"],
            "Clients/Renamed"
        );
        let pair = |series: &str, folder: &str| (series.to_owned(), folder.to_owned());
        assert_eq!(
            series_rules().await,
            [
                pair("deep", "Clients/Renamed/Deep"),
                pair("other", "Other"),
                pair("sibling", "Clients/Subway"),
                pair("sub", "Clients/Renamed"),
            ]
        );
        folders::create(&runtime, "Other".into())
            .unwrap()
            .receive()
            .await
            .unwrap();
        assert!(
            folders::rename(&runtime, "Other".into(), "Clients".into(), None)
                .unwrap()
                .receive()
                .await
                .is_err()
        );
        let icon = super::resource_list::Glyph::Emoji("📁".into());
        for update in [
            folders::Update::Instructions("Weekly client calls".into()),
            folders::Update::Icon(icon.clone()),
        ] {
            folders::update(&runtime, "Clients".into(), update)
                .unwrap()
                .receive()
                .await
                .unwrap();
        }
        let row = &execute(
            &runtime,
            "SELECT instructions,icon_json FROM folders WHERE path='Clients' AND deleted_at IS NULL",
            vec![],
        )
        .await[0];
        assert_eq!(row["instructions"], "Weekly client calls");
        assert_eq!(
            super::resource_list::Glyph::folder(row["icon_json"].as_str().unwrap()),
            icon
        );
        folders::delete(&runtime, "Clients".into(), None)
            .unwrap()
            .receive()
            .await
            .unwrap();
        assert!(
            execute(
                &runtime,
                "SELECT id FROM folders WHERE path LIKE 'Clients%' AND deleted_at IS NULL",
                vec![]
            )
            .await
            .is_empty()
        );
        let note = &execute(
            &runtime,
            "SELECT folder_path,deleted_at FROM sessions WHERE id='note'",
            vec![],
        )
        .await[0];
        assert_eq!(note["folder_path"], "");
        assert!(note["deleted_at"].is_null());
        assert_eq!(series_rules().await, [pair("other", "Other")]);
        runtime.shutdown().await.unwrap();
    });
}

#[test]
fn folder_rename_and_delete_match_paths_literally() {
    block_on(async {
        let (_directory, runtime) = start().await;
        let long_relative = ["a", "b", "c"]
            .into_iter()
            .map(|c| c.repeat(64))
            .collect::<Vec<_>>()
            .join("/");
        let long_path = format!("Q1_2026/{long_relative}");

        // Rename Q1_2026 -> Archive: must rewrite exact, '/' and '\' descendants, and leave
        // look-alikes (`_`/`%` wildcards, case variants, siblings) untouched.
        execute(
            &runtime,
            "INSERT INTO folders (id, path) VALUES
               ('own', 'Q1_2026'), ('child', 'Q1_2026/Notes'), ('backslash', 'Q1_2026\\Win'),
               ('lookalike', 'Q1-2026/Notes'), ('cased', 'q1_2026/Notes'), ('percent', 'Q1%2026/Notes')",
            vec![],
        )
        .await;
        execute(
            &runtime,
            "INSERT INTO sessions (id, title, folder_path) VALUES
               ('own', 'Own', 'Q1_2026'), ('child', 'Child', 'Q1_2026/Notes'),
               ('backslash', 'Win', 'Q1_2026\\Win'), ('long', 'Long', ?),
               ('lookalike', 'Lookalike', 'Q1-2026/Notes'), ('cased', 'Cased', 'q1_2026/Notes'),
               ('percent', 'Percent', 'Q1%2026/Notes'), ('sibling', 'Sibling', 'Q1_2026_extra/Notes')",
            vec![json!(long_path)],
        )
        .await;
        execute(
            &runtime,
            "INSERT INTO folder_attachments (id, folder_path) VALUES
               ('child', 'Q1_2026/Notes'), ('backslash', 'Q1_2026\\Win'),
               ('lookalike', 'Q1-2026/Notes'), ('cased', 'q1_2026/Notes')",
            vec![],
        )
        .await;

        // Session-only target collision is detected, while look-alike names do not collide.
        execute(
            &runtime,
            "INSERT INTO sessions (id, title, folder_path) VALUES ('taken', 'Taken', 'Busy_Target/Sub')",
            vec![],
        )
        .await;
        assert!(
            folders::rename(&runtime, "Q1_2026".into(), "Busy_Target".into(), None)
                .unwrap()
                .receive()
                .await
                .is_err()
        );
        // Clean up the temporary collision fixture before renaming.
        execute(&runtime, "DELETE FROM sessions WHERE id = 'taken'", vec![]).await;

        folders::rename(&runtime, "Q1_2026".into(), "Archive".into(), None)
            .unwrap()
            .receive()
            .await
            .unwrap();

        let pairs = |rows: Vec<Value>, col: &str| {
            rows.into_iter()
                .map(|row| {
                    (
                        row["id"].as_str().unwrap().to_owned(),
                        row[col].as_str().unwrap().to_owned(),
                    )
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(
            pairs(
                execute(
                    &runtime,
                    "SELECT id, folder_path FROM sessions ORDER BY id",
                    vec![],
                )
                .await,
                "folder_path"
            ),
            vec![
                ("backslash".into(), "Archive/Win".into()),
                ("cased".into(), "q1_2026/Notes".into()),
                ("child".into(), "Archive/Notes".into()),
                ("long".into(), format!("Archive/{long_relative}")),
                ("lookalike".into(), "Q1-2026/Notes".into()),
                ("own".into(), "Archive".into()),
                ("percent".into(), "Q1%2026/Notes".into()),
                ("sibling".into(), "Q1_2026_extra/Notes".into()),
            ]
        );
        assert_eq!(
            pairs(
                execute(
                    &runtime,
                    "SELECT id, folder_path FROM folder_attachments WHERE deleted_at IS NULL ORDER BY id",
                    vec![],
                )
                .await,
                "folder_path"
            ),
            vec![
                ("backslash".into(), "Archive/Win".into()),
                ("cased".into(), "q1_2026/Notes".into()),
                ("child".into(), "Archive/Notes".into()),
                ("lookalike".into(), "Q1-2026/Notes".into()),
            ]
        );

        // Delete Archive (including a backslash child and an overlong renamed path).
        execute(
            &runtime,
            "INSERT INTO sessions (id, title, folder_path) VALUES ('win2', 'Win2', 'Archive\\Sub')",
            vec![],
        )
        .await;
        execute(
            &runtime,
            "INSERT INTO folder_attachments (id, folder_path) VALUES ('win2', 'Archive\\Sub')",
            vec![],
        )
        .await;
        folders::delete(&runtime, "Archive".into(), None)
            .unwrap()
            .receive()
            .await
            .unwrap();

        assert_eq!(
            pairs(
                execute(
                    &runtime,
                    "SELECT id, path FROM folders WHERE deleted_at IS NULL ORDER BY id",
                    vec![],
                )
                .await,
                "path"
            ),
            vec![
                ("cased".into(), "q1_2026/Notes".into()),
                ("lookalike".into(), "Q1-2026/Notes".into()),
                ("percent".into(), "Q1%2026/Notes".into()),
            ]
        );
        assert_eq!(
            pairs(
                execute(
                    &runtime,
                    "SELECT id, folder_path FROM sessions ORDER BY id",
                    vec![],
                )
                .await,
                "folder_path"
            ),
            vec![
                ("backslash".into(), "".into()),
                ("cased".into(), "q1_2026/Notes".into()),
                ("child".into(), "".into()),
                ("long".into(), "".into()),
                ("lookalike".into(), "Q1-2026/Notes".into()),
                ("own".into(), "".into()),
                ("percent".into(), "Q1%2026/Notes".into()),
                ("sibling".into(), "Q1_2026_extra/Notes".into()),
                ("win2".into(), "".into()),
            ]
        );
        assert_eq!(
            pairs(
                execute(
                    &runtime,
                    "SELECT id, folder_path FROM folder_attachments WHERE deleted_at IS NULL ORDER BY id",
                    vec![],
                )
                .await,
                "folder_path"
            ),
            vec![
                ("cased".into(), "q1_2026/Notes".into()),
                ("lookalike".into(), "Q1-2026/Notes".into()),
            ]
        );
        runtime.shutdown().await.unwrap();
    });
}

/// A rename whose series-rules read failed returned after the files moved but before the
/// rollback, so the folder sat at the new path while the catalog kept the old one.
#[test]
fn a_folder_rename_that_fails_before_its_transaction_leaves_the_files_in_place() {
    block_on(async {
        let (directory, runtime) = start().await;
        folders::create(&runtime, "Clients".into())
            .unwrap()
            .receive()
            .await
            .unwrap();
        execute(
            &runtime,
            "ALTER TABLE app_settings RENAME TO app_settings_hidden",
            vec![],
        )
        .await;
        assert!(
            folders::rename(&runtime, "Clients".into(), "Renamed".into(), None)
                .unwrap()
                .receive()
                .await
                .is_err()
        );
        assert!(directory.path().join("vault/sessions/Clients").exists());
        assert!(!directory.path().join("vault/sessions/Renamed").exists());
        runtime.shutdown().await.unwrap();
    });
}

#[test]
fn template_route_writes_keep_stored_json_and_settings_consistent() {
    block_on(async {
        let (_directory, runtime) = start().await;
        let id = templates::create(&runtime)
            .unwrap()
            .receive()
            .await
            .unwrap();
        let library = |rows: Vec<Value>| templates::decode_library(&rows);
        let stored = library(execute(&runtime, templates::LIBRARY_SQL, vec![]).await);
        let created = stored
            .templates
            .iter()
            .find(|template| template.id == id)
            .unwrap();
        assert_eq!(created.title.as_ref(), "New Template");
        assert_eq!(
            created.icon,
            super::resource_list::Glyph::template_default()
        );
        templates::save(
            &runtime,
            id.clone(),
            templates::Changes {
                title: Some("Standup".into()),
                targets: Some(vec!["Engineering".into()]),
                sections: Some(vec![templates::Section {
                    title: "Blockers".into(),
                    description: "{{ notes }}".into(),
                }]),
                ..Default::default()
            },
        )
        .unwrap()
        .receive()
        .await
        .unwrap();
        let row = &execute(
            &runtime,
            "SELECT title,description,targets_json,sections_json FROM templates WHERE id=?",
            vec![json!(id)],
        )
        .await[0];
        assert_eq!(row["title"], "Standup");
        assert_eq!(row["description"], "");
        assert_eq!(row["targets_json"], r#"["Engineering"]"#);
        assert_eq!(
            row["sections_json"],
            r#"[{"title":"Blockers","description":"{{ notes }}"}]"#
        );
        // Duplicates copy stored JSON verbatim, even when it cannot be decoded.
        execute(
            &runtime,
            "UPDATE templates SET sections_json='{kept' WHERE id=?",
            vec![json!(id)],
        )
        .await;
        let copy = templates::duplicate(&runtime, id.clone())
            .unwrap()
            .receive()
            .await
            .unwrap();
        let row = &execute(
            &runtime,
            "SELECT title,pinned,sections_json FROM templates WHERE id=?",
            vec![json!(copy)],
        )
        .await[0];
        assert_eq!(row["title"], "Standup (Copy)");
        assert_eq!(row["sections_json"], "{kept");
        let updated = |runtime: &RuntimeHandle, id: Arc<str>| {
            let runtime = runtime.clone();
            async move {
                execute(
                    &runtime,
                    "SELECT pinned,pin_order,updated_at FROM templates WHERE id=?",
                    vec![json!(id)],
                )
                .await[0]
                    .clone()
            }
        };
        let before = updated(&runtime, copy.clone()).await;
        for target in [id.clone(), copy.clone()] {
            templates::toggle_favorite(&runtime, target)
                .unwrap()
                .receive()
                .await
                .unwrap();
        }
        let after = updated(&runtime, copy.clone()).await;
        assert_eq!(after["pinned"], 1);
        assert_eq!(after["pin_order"], 2);
        assert_eq!(after["updated_at"], before["updated_at"]);
        templates::toggle_favorite(&runtime, copy.clone())
            .unwrap()
            .receive()
            .await
            .unwrap();
        assert_eq!(updated(&runtime, copy.clone()).await["pin_order"], 0);
        templates::set_default(&runtime, copy.clone())
            .unwrap()
            .receive()
            .await
            .unwrap();
        let stored = library(execute(&runtime, templates::LIBRARY_SQL, vec![]).await);
        assert_eq!(stored.default_id, copy);
        templates::delete(&runtime, copy.clone())
            .unwrap()
            .receive()
            .await
            .unwrap();
        let stored = library(execute(&runtime, templates::LIBRARY_SQL, vec![]).await);
        assert!(stored.default_id.is_empty());
        assert!(stored.templates.iter().all(|template| template.id != copy));
        runtime.shutdown().await.unwrap();
    });
}

#[test]
fn event_command_reuses_a_note_for_the_same_event() {
    block_on(async {
        let (_directory, runtime) = start().await;
        execute(&runtime,"INSERT INTO events(id,title,started_at,ended_at,participants_json) VALUES ('event','Planning','2026-09-21T10:00:00Z','2026-09-21T11:00:00Z','[{\"email\":\"person@example.com\",\"name\":\"Person\"},{\"email\":\"PERSON@example.com\"}]')",vec![]).await;
        let first = super::calendar::open_event(&runtime, "event".into(), Some("owner".into()))
            .unwrap()
            .receive()
            .await
            .unwrap();
        let again = super::calendar::open_event(&runtime, "event".into(), Some("owner".into()))
            .unwrap()
            .receive()
            .await
            .unwrap();
        assert_eq!(first, again);
        assert_eq!(
            execute(
                &runtime,
                "SELECT owner_user_id FROM sessions WHERE id=?",
                vec![json!(first.0)]
            )
            .await[0]["owner_user_id"],
            "owner"
        );
        assert_eq!(
            execute(
                &runtime,
                "SELECT id FROM session_participants WHERE session_id=?",
                vec![json!(first.0)]
            )
            .await
            .len(),
            1
        );
        runtime.shutdown().await.unwrap();
    });
}

#[test]
fn enabled_starters_run_on_their_trigger_and_record_the_last_run() {
    block_on(async {
        let (directory, runtime) = start().await;
        let session = runtime
            .create_note("Weekly sync".into())
            .unwrap()
            .receive()
            .await
            .unwrap()
            .summary
            .id;
        let exports = directory.path().join("exports");
        execute(
            &runtime,
            "INSERT INTO app_settings(id,value_json) VALUES ('automation_markdown_export_enabled','true'),('automation_markdown_export_directory',?),('automation_slack_recap_channel',?)",
            vec![
                json!(json!(exports.to_string_lossy()).to_string()),
                json!(json!(r#"{"id":"C1","name":"eng"}"#).to_string()),
            ],
        )
        .await;
        let run = |trigger| {
            super::automation_runner::run_starters(&runtime, trigger, session.clone(), None)
                .unwrap()
                .receive()
        };
        // Slack is not enabled, so the summary trigger has nothing to run.
        assert!(
            run(super::automation_runner::Trigger::NoteEnhanced)
                .await
                .unwrap()
                .is_empty()
        );
        for _ in 0..2 {
            let messages = run(super::automation_runner::Trigger::MeetingCompleted)
                .await
                .unwrap();
            assert!(messages[0].ends_with(".md"), "{messages:?}");
        }
        let settings = automations::Settings::decode(
            &execute(&runtime, automations::SETTINGS_SQL, vec![]).await,
        );
        let last = settings
            .starter_last_run(automations::StarterId::MarkdownExport)
            .unwrap();
        assert!(last.success);
        assert_eq!(std::fs::read_dir(&exports).unwrap().count(), 1);
        runtime.shutdown().await.unwrap();
    });
}

#[test]
fn workflow_crud_executes_real_markdown_export_and_blocks_duplicate_delivery() {
    block_on(async {
        let (directory, runtime) = start().await;
        let session = runtime
            .create_note("Résumé / 日本".into())
            .unwrap()
            .receive()
            .await
            .unwrap();
        let mut workflow = Workflow::empty(None, None, "Export");
        workflow.steps = vec![Step::Markdown {
            id: "step".into(),
            directory: directory.path().join("exports").to_string_lossy().into(),
            options: None,
        }];
        workflow.enabled = true;
        let id = workflow.id.clone();
        automations::save(&runtime, workflow)
            .unwrap()
            .receive()
            .await
            .unwrap();
        let path =
            super::automation_runner::run(&runtime, id.clone(), session.summary.id.clone(), None)
                .unwrap()
                .receive()
                .await
                .unwrap();
        assert!(
            std::fs::read_to_string(path)
                .unwrap()
                .contains("Résumé / 日本")
        );
        assert!(
            super::automation_runner::run(&runtime, id.clone(), session.summary.id, None)
                .unwrap()
                .receive()
                .await
                .is_err()
        );
        let stored = execute(
            &runtime,
            "SELECT value_json FROM app_settings WHERE id='automation_workflows'",
            vec![],
        )
        .await;
        let settings = automations::Settings::decode(&[json!({
            "id": automations::WORKFLOWS,
            "value_json": stored[0]["value_json"],
        })]);
        let run = settings.workflow(&id).unwrap().last_run.clone().unwrap();
        assert!(run.success);
        automations::delete(&runtime, Some(id.clone()), None)
            .unwrap()
            .receive()
            .await
            .unwrap();
        let stored = execute(
            &runtime,
            "SELECT value_json FROM app_settings WHERE id='automation_workflows'",
            vec![],
        )
        .await;
        assert_eq!(
            super::mutations::decode_json_text(stored[0]["value_json"].as_str().unwrap()).unwrap(),
            json!([])
        );
        runtime.shutdown().await.unwrap();
    });
}

#[test]
fn calendar_lists_events_and_unlinked_notes_on_their_start_day() {
    block_on(async {
        let (_directory, runtime) = start().await;
        execute(
            &runtime,
            "INSERT INTO calendars(id,name,enabled,color) VALUES ('work','Work',1,'#4f46e5')",
            vec![],
        )
        .await;
        for (id, tracking, start, end, all_day) in [
            ("all-day", "all", "2024-02-28", "2024-03-01", 1),
            ("ignored", "ignored", "2024-02-29", "2024-03-01", 1),
            (
                "meeting",
                "timed",
                "2024-02-29T12:00:00Z",
                "2024-02-29T13:00:00Z",
                0,
            ),
            ("outside", "far", "2024-05-01T12:00:00Z", "", 0),
        ] {
            execute(&runtime,"INSERT INTO events(id,title,calendar_id,tracking_id_event,started_at,ended_at,is_all_day) VALUES (?,?,'work',?,?,?,?)",
                vec![json!(id),json!(id),json!(tracking),json!(start),json!(end),json!(all_day)]).await;
        }
        execute(
            &runtime,
            "INSERT INTO sessions(id,title,event_id,created_at) VALUES
                ('linked','Meeting','meeting','2024-02-29T12:00:00Z'),
                ('note','Standalone','','2024-02-29T15:00:00Z'),
                ('untitled','','','2024-02-29T15:00:00Z')",
            vec![],
        )
        .await;
        execute(
            &runtime,
            "INSERT INTO app_settings(id,value_json) VALUES ('ignored_events',?)",
            vec![json!(
                "[{\"tracking_id\":\"ignored\",\"last_seen\":\"2024-02-29\"}]"
            )],
        )
        .await;
        let days = month_days(NaiveDate::from_ymd_opt(2024, 2, 1).unwrap(), 1);
        let page = load_calendar(
            &runtime,
            days[0],
            *days.last().unwrap(),
            CancellationToken::new(),
        )
        .unwrap()
        .receive()
        .await
        .unwrap();
        let clock = Clock {
            use_24_hour_time: false,
            timezone: Some(chrono_tz::UTC),
        };
        let by_day = by_day(&page.items, &clock);
        let leap = by_day[&NaiveDate::from_ymd_opt(2024, 2, 29).unwrap()]
            .iter()
            .map(|item| (item.id.as_ref(), item.note, item.session.clone()))
            .collect::<Vec<_>>();
        assert_eq!(
            leap,
            [
                ("meeting", false, Some(SessionId("linked".into()))),
                ("note", true, Some(SessionId("note".into()))),
            ]
        );
        assert_eq!(
            by_day[&NaiveDate::from_ymd_opt(2024, 2, 28).unwrap()][0]
                .id
                .as_ref(),
            "all-day"
        );
        assert!(!page.items.iter().any(|item| item.id.as_ref() == "outside"));
        assert!(!by_day.contains_key(&NaiveDate::from_ymd_opt(2024, 3, 1).unwrap()));
        runtime.shutdown().await.unwrap();
    });
}

#[test]
fn deleting_an_event_or_its_series_hides_it_from_the_timeline() {
    use anlg_db_app::IgnoredCalendarItemKind;
    block_on(async {
        let (_directory, runtime) = start().await;
        for (id, tracking, series, offset) in [
            ("once", "t-once", "", "+1 hours"),
            ("weekly", "t-weekly", "s-weekly", "+2 hours"),
            ("weekly-next", "t-weekly-next", "s-weekly", "+3 hours"),
        ] {
            execute(
                &runtime,
                "INSERT INTO events(id,title,calendar_id,tracking_id_event,recurrence_series_id,started_at,ended_at)
                VALUES (?1,?1,'work',?2,?3,strftime('%Y-%m-%dT%H:%M:%SZ','now',?4),
                    strftime('%Y-%m-%dT%H:%M:%SZ','now',?4,'+1 hours'))",
                vec![json!(id), json!(tracking), json!(series), json!(offset)],
            )
            .await;
        }
        let events = || async { upcoming_events(&runtime).await.events };
        let first = events().await;
        assert_eq!(
            (first[0].tracking.as_ref(), first[1].series.as_ref()),
            ("t-once", "s-weekly")
        );
        let ignore = |kind, id: &str| super::timeline::ignore(&runtime, kind, id.into());
        ignore(IgnoredCalendarItemKind::Events, "t-once")
            .unwrap()
            .receive()
            .await
            .unwrap();
        let ids = events()
            .await
            .iter()
            .map(|event| event.id.to_string())
            .collect::<Vec<_>>();
        assert_eq!(ids, ["weekly", "weekly-next"]);
        ignore(IgnoredCalendarItemKind::Series, "s-weekly")
            .unwrap()
            .receive()
            .await
            .unwrap();
        assert!(events().await.is_empty());
        runtime.shutdown().await.unwrap();
    });
}
