use std::path::{Path, PathBuf};

use desktop_gpui::{
    device_only::{EXPORT_ELSEWHERE, FILE_ELSEWHERE, STORAGE_ELSEWHERE},
    editor::AttachmentService,
    product::local::{
        data,
        export::{self, ExportOptions, Format},
        imports,
        storage::PreparedMove,
    },
    workspace::{
        automation_runner::{self, Trigger, run_starters},
        folders::{MaterialCommand, material_command},
    },
};
use desktop_runtime::{CancellationToken, Profile, RuntimeHandle, SessionId};
use serde_json::{Value, json};

const FOLDER: &str = "automation_markdown_export_directory";

async fn write(runtime: &RuntimeHandle, sql: &'static str, params: Vec<Value>) {
    runtime
        .submit(move |services| async move {
            services.executor.execute(sql.into(), params).await.unwrap();
            Ok(())
        })
        .unwrap()
        .receive()
        .await
        .unwrap();
}

async fn save(runtime: &RuntimeHandle, key: &str, value: Value) {
    write(
        runtime,
        "INSERT OR REPLACE INTO app_settings(id,value_json) VALUES (?,?)",
        vec![json!(key), json!(value.to_string())],
    )
    .await;
}

async fn saved(runtime: &RuntimeHandle, key: &'static str) -> String {
    runtime
        .submit(move |services| async move {
            let rows = services
                .executor
                .execute(
                    "SELECT value_json FROM app_settings WHERE id = ?".into(),
                    vec![json!(key)],
                )
                .await
                .unwrap();
            Ok(rows[0]["value_json"].as_str().unwrap().to_owned())
        })
        .unwrap()
        .receive()
        .await
        .unwrap()
}

#[tokio::test]
async fn exports_stay_on_this_computer_and_keep_the_saved_folder() {
    let profile = tempfile::tempdir().unwrap();
    let exports = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: profile.path().join("library.sqlite"),
    })
    .unwrap();
    ready.receive().await.unwrap();
    write(
        &runtime,
        "INSERT INTO sessions(id,title) VALUES ('00000000-0000-4000-8000-000000000001','Sync')",
        vec![],
    )
    .await;
    write(
        &runtime,
        "INSERT INTO session_documents(id,session_id,kind,body_format,body) VALUES ('d','00000000-0000-4000-8000-000000000001','summary','markdown','Summary')",
        vec![],
    )
    .await;
    save(&runtime, "automation_markdown_export_enabled", json!(true)).await;
    let session = SessionId("00000000-0000-4000-8000-000000000001".into());
    let meeting = data::snapshot(&runtime, session.clone()).await.unwrap();
    let options = ExportOptions {
        format: Format::Markdown,
        ..ExportOptions::default()
    };
    let run = async || {
        run_starters(&runtime, Trigger::MeetingCompleted, session.clone(), None)
            .unwrap()
            .receive()
            .await
            .unwrap()
    };

    let workflow = |folder: &Path| {
        json!([{
            "id": "w",
            "name": "Archive",
            "enabled": true,
            "trigger": "meeting_completed",
            "steps": [{"id": "1", "type": "markdown_export", "directory": folder}],
        }])
    };
    let run_workflow = async || {
        automation_runner::run(&runtime, "w".into(), session.clone(), None)
            .unwrap()
            .receive()
            .await
    };

    anlg_http::restrict_to_this_device();

    for folder in [r"\\server.invalid\share\notes", "//server.invalid/share"] {
        save(&runtime, FOLDER, json!(folder)).await;
        assert_eq!(run().await, [EXPORT_ELSEWHERE]);
        assert_eq!(saved(&runtime, FOLDER).await, json!(folder).to_string());
        assert!(
            saved(&runtime, "automation_markdown_export_last_run")
                .await
                .contains(EXPORT_ELSEWHERE)
        );
        let refused = export::export(&meeting, &options, &Path::new(folder).join("Sync.md"));
        assert_eq!(refused.unwrap_err().to_string(), EXPORT_ELSEWHERE);
        let library = profile.path().join("missing");
        let refused = PreparedMove::prepare(&library, Path::new(folder), &CancellationToken::new());
        assert_eq!(refused.unwrap_err().to_string(), STORAGE_ELSEWHERE);
        save(
            &runtime,
            "automation_workflows",
            workflow(Path::new(folder)),
        )
        .await;
        let refused = run_workflow().await.unwrap_err();
        assert_eq!(refused.to_string(), EXPORT_ELSEWHERE);
        let stored = saved(&runtime, "automation_workflows").await;
        assert!(stored.contains(EXPORT_ELSEWHERE));
        assert!(!stored.contains("processedSessionIds"), "{stored}");
    }

    save(&runtime, FOLDER, json!(exports.path())).await;
    let written = run().await.remove(0);
    assert!(Path::new(&written).starts_with(exports.path()));
    assert!(Path::new(&written).is_file());
    save(
        &runtime,
        "automation_workflows",
        workflow(&exports.path().join("workflow")),
    )
    .await;
    assert!(Path::new(&run_workflow().await.unwrap()).is_file());
    let manual = exports.path().join("Sync.md");
    export::export(&meeting, &options, &manual).unwrap();
    assert!(manual.is_file());

    write(
        &runtime,
        "INSERT INTO folders(id,path) VALUES ('f','Clients')",
        vec![],
    )
    .await;
    let attachments = AttachmentService::new(runtime.clone(), profile.path().join("vault"));
    let add = async |file: PathBuf| {
        [
            attachments
                .import(session.clone(), file.clone())
                .await
                .err(),
            imports::read_files(vec![file.clone()])
                .err()
                .map(|error| error.to_string()),
            data::import_files(&runtime, vec![file.clone()], CancellationToken::new())
                .await
                .err()
                .map(|error| error.to_string()),
            material_command(&runtime, "Clients".into(), MaterialCommand::Import(file))
                .unwrap()
                .receive()
                .await
                .err()
                .map(|error| error.to_string()),
        ]
    };
    let refused = add("//server.invalid/share/Sync.md".into()).await;
    assert_eq!(
        refused,
        [const { Some(FILE_ELSEWHERE) }; 4].map(|text| text.map(str::to_owned))
    );
    assert_eq!(add(manual).await, [const { None }; 4]);
}
