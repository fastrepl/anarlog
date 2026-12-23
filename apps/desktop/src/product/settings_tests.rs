use std::time::Instant;

use desktop_runtime::{Profile, RuntimeHandle};
use futures::executor::block_on;

use super::*;
use crate::test_support::wait_until;

fn row(key: &str, value: Value, rank: u64) -> Value {
    json!({ "id": key, "value_json": value.to_string(), "source_rank": rank })
}

#[test]
fn direct_synced_legacy_defaults_and_corruption_follow_shipping_precedence() {
    let rows = [
        row(
            LEGACY_SETTINGS,
            json!({"general": {"theme": "dark", "saveAudioAfterMeeting": false}, "language": {"ai_language": ""}}),
            0,
        ),
        row(
            LEGACY_MAIN,
            json!({"export_directory": "/legacy", "spoken_languages": "en, ja, "}),
            0,
        ),
        row("theme", json!("light"), 0),
        row("theme", json!("system"), 1),
        row("export_directory", json!(""), 0),
        json!({"id": "ai_language", "value_json": "{broken", "source_rank": 0}),
    ];
    let snapshot = decode(&rows).unwrap();
    assert_eq!(snapshot["theme"].value, "system");
    assert_eq!(snapshot["theme"].source, "Synced");
    assert_eq!(snapshot["export_directory"].value, "");
    assert_eq!(snapshot["ai_language"].value, "");
    assert_eq!(snapshot["ai_language"].source, "Legacy");
    assert_eq!(snapshot["audio_retention"].value, "none");
    assert_eq!(snapshot["spoken_languages"].value, r#"["en","ja"]"#);
    assert_eq!(snapshot["automatic_updates"].value, true);
    assert!(Arc::ptr_eq(
        &snapshot["theme"].revision.context,
        &snapshot["ai_language"].revision.context
    ));
}

#[test]
fn invalid_synced_value_falls_back_to_legacy_without_reviving_shadowed_local() {
    let snapshot = decode(&[
        row("theme", json!("light"), 0),
        row("theme", json!(false), 1),
        row(LEGACY_SETTINGS, json!({"general": {"theme": "dark"}}), 0),
    ])
    .unwrap();
    assert_eq!(snapshot["theme"].value, "dark");
    assert_eq!(snapshot["theme"].source, "Legacy");
}

#[test]
fn synced_rows_override_only_synced_preferences_that_are_not_managed() {
    let managed = |key: &str| json!({ "id": key, "value_json": null, "source_rank": 2 });
    let snapshot = decode(&[
        row("current_llm_provider", json!("local"), 0),
        row("current_llm_provider", json!("custom"), 1),
        row("telemetry_consent", json!(false), 0),
        row("telemetry_consent", json!(true), 1),
        managed("telemetry_consent"),
        row("theme", json!("light"), 0),
        row("theme", json!("dark"), 1),
        managed("theme"),
        row("week_start", json!("sunday"), 0),
        row("week_start", json!("monday"), 1),
    ])
    .unwrap();
    assert_eq!(snapshot["current_llm_provider"].value, "local");
    assert_eq!(snapshot["current_llm_provider"].source, "Device");
    assert_eq!(snapshot["telemetry_consent"].value, false);
    assert_eq!(snapshot["telemetry_consent"].source, "Managed");
    assert_eq!(snapshot["theme"].value, "light");
    assert_eq!(snapshot["theme"].source, "Managed");
    assert_eq!(snapshot["week_start"].value, "monday");
    assert_eq!(snapshot["week_start"].source, "Synced");
}

#[test]
fn normalization_retains_empty_choices_and_rejects_invalid_direct_values() {
    let def = definition("spoken_languages").unwrap();
    assert_eq!(normalize(def, json!([]), true), Some(json!("[]")));
    assert_eq!(normalize(def, json!("[]"), true), Some(json!("[]")));
    assert_eq!(normalize(def, json!("en,ja"), true), None);
    assert_eq!(
        normalize(def, json!("en,ja"), false),
        Some(json!(r#"["en","ja"]"#))
    );
    assert_eq!(normalize(def, json!("{}"), false), None);
    let def = definition("audio_retention").unwrap();
    assert_eq!(normalize(def, json!(false), true), Some(json!("none")));
    assert_eq!(normalize(def, json!(true), true), Some(json!("forever")));
    assert_eq!(normalize(def, json!("unknown"), true), None);
    assert_eq!(
        normalize(definition("export_directory").unwrap(), json!(""), true),
        Some(json!(""))
    );
    assert_eq!(
        normalize(definition("autostart").unwrap(), json!("false"), true),
        None
    );
}

#[test]
fn drafts_survive_snapshots_and_keep_original_conflict_revision() {
    let initial = decode(&[row("export_directory", json!("/old"), 0)]).unwrap();
    let changed = decode(&[row("export_directory", json!("/remote"), 0)]).unwrap();
    let mut draft = Draft::new(initial["export_directory"].clone());
    draft.dirty = true;
    draft.text = "/my-edit".into();
    draft.observe(changed["export_directory"].clone());
    assert_eq!(draft.text, "/my-edit");
    assert_eq!(draft.base, initial["export_directory"]);
    draft.dirty = false;
    draft.saving = true;
    draft.observe(changed["export_directory"].clone());
    assert_eq!(draft.text, "/my-edit");
    draft.saving = false;
    draft.observe(changed["export_directory"].clone());
    assert_eq!(draft.text, "/remote");
}

#[test]
fn restore_uses_latest_snapshot_and_save_ack_keeps_edits_typed_while_pending() {
    let original = decode(&[row("export_directory", json!("/original"), 0)]).unwrap();
    let saved = decode(&[row("export_directory", json!("/submitted"), 0)]).unwrap();
    let remote = decode(&[row("export_directory", json!("/remote"), 0)]).unwrap();
    let mut draft = Draft::new(original["export_directory"].clone());
    draft.dirty = true;
    draft.saving = true;
    draft.text = "/typed-while-saving".into();
    draft.observe(remote["export_directory"].clone());
    draft.saved(saved["export_directory"].clone(), "/submitted");
    assert!(draft.dirty);
    assert!(!draft.saving);
    assert_eq!(draft.base, saved["export_directory"]);
    assert_eq!(draft.text, "/typed-while-saving");
    draft.restore();
    assert!(!draft.dirty);
    assert_eq!(draft.text, "/remote");
}

#[test]
fn oversized_values_are_errors_not_empty_successes() {
    assert!(matches!(
        decode(&[json!({"id": "export_directory", "oversized": 1})]),
        Err(ServiceError::Unsupported(_))
    ));
}

struct Fixture {
    directory: tempfile::TempDir,
    runtime: RuntimeHandle,
}

impl Fixture {
    async fn start() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        Self { directory, runtime }
    }

    async fn insert(&self, key: &str, value: Value, synced: bool) {
        let key = key.to_string();
        self.runtime
            .submit(move |services| async move {
                services
                    .executor
                    .execute(
                        format!(
                            "INSERT INTO {} (id, value_json, updated_at) VALUES (?, ?, 'fixture')
                 ON CONFLICT(id) DO UPDATE SET value_json = excluded.value_json",
                            if synced {
                                "synced_preferences"
                            } else {
                                "app_settings"
                            }
                        ),
                        vec![json!(key), json!(value.to_string())],
                    )
                    .await
                    .map_err(|error| ServiceError::Failed(error.to_string().into()))?;
                Ok(())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
    }

    async fn execute(&self, sql: &'static str) {
        self.runtime
            .submit(move |services| async move {
                services
                    .executor
                    .execute(sql.into(), vec![])
                    .await
                    .map_err(|error| ServiceError::Failed(error.to_string().into()))
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
    }

    async fn snapshot(&self) -> Snapshot {
        let watch = watch(&self.runtime).unwrap().receive().await.unwrap();
        let result = decode(&watch.snapshots.borrow().rows).unwrap();
        watch.unsubscribe().await.unwrap();
        result
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let runtime = self.runtime.clone();
        let _ = std::thread::spawn(move || block_on(runtime.shutdown())).join();
    }
}

#[test]
fn canonical_database_writes_are_durable_independent_and_conflict_checked() {
    block_on(async {
        let mut fixture = Fixture::start().await;
        let original = fixture.snapshot().await;
        let updated = save(
            &fixture.runtime,
            "export_directory".into(),
            original["export_directory"].clone(),
            json!("/notes"),
        )
        .unwrap()
        .receive()
        .await
        .unwrap();
        assert_eq!(updated.value, "/notes");
        assert!(matches!(
            save(
                &fixture.runtime,
                "export_directory".into(),
                original["export_directory"].clone(),
                json!("/overwrite")
            )
            .unwrap()
            .receive()
            .await,
            Err(ServiceError::Conflict)
        ));
        save(
            &fixture.runtime,
            "live_caption_position".into(),
            original["live_caption_position"].clone(),
            json!("bottomCenter"),
        )
        .unwrap()
        .receive()
        .await
        .unwrap();
        let current = fixture.snapshot().await;
        assert_eq!(current["export_directory"].value, "/notes");
        assert_eq!(current["live_caption_position"].value, "bottomCenter");
        drop(
            save(
                &fixture.runtime,
                "export_directory".into(),
                current["export_directory"].clone(),
                json!("/admitted-write"),
            )
            .unwrap(),
        );
        fixture.runtime.shutdown().await.unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: fixture.directory.path().join("library.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        fixture.runtime = runtime;
        let reopened = fixture.snapshot().await;
        assert_eq!(reopened["export_directory"].value, "/admitted-write");
        assert_eq!(reopened["live_caption_position"].value, "bottomCenter");
    });
}

#[test]
fn upcoming_meetings_filter_defaults_on_and_keeps_the_all_events_choice_after_restart() {
    block_on(async {
        let mut fixture = Fixture::start().await;
        let original = fixture.snapshot().await;
        assert!(Timeline::new(&original).upcoming_meetings_only);
        save(
            &fixture.runtime,
            "home_upcoming_meetings_only".into(),
            original["home_upcoming_meetings_only"].clone(),
            json!(false),
        )
        .unwrap()
        .receive()
        .await
        .unwrap();
        fixture.runtime.shutdown().await.unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: fixture.directory.path().join("library.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        fixture.runtime = runtime;
        assert!(!Timeline::new(&fixture.snapshot().await).upcoming_meetings_only);
    });
}

#[test]
fn notes_start_in_the_centered_column_and_keep_full_width_after_restart() {
    block_on(async {
        let mut fixture = Fixture::start().await;
        let original = fixture.snapshot().await;
        assert!(!Timeline::new(&original).note_full_width);
        save(
            &fixture.runtime,
            "note_full_width".into(),
            original["note_full_width"].clone(),
            json!(true),
        )
        .unwrap()
        .receive()
        .await
        .unwrap();
        fixture.runtime.shutdown().await.unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: fixture.directory.path().join("library.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        fixture.runtime = runtime;
        assert!(Timeline::new(&fixture.snapshot().await).note_full_width);
    });
}

#[test]
fn workspace_binding_change_blocks_stale_synced_preference_and_correctly_scopes_retry() {
    block_on(async {
        let fixture = Fixture::start().await;
        fixture
            .insert(BINDING, json!({"workspace_id": "workspace-a"}), false)
            .await;
        let old = fixture.snapshot().await;
        fixture
            .insert(BINDING, json!({"workspace_id": "workspace-b"}), false)
            .await;
        assert!(matches!(
            save(
                &fixture.runtime,
                "use_24_hour_time".into(),
                old["use_24_hour_time"].clone(),
                json!(true)
            )
            .unwrap()
            .receive()
            .await,
            Err(ServiceError::Conflict)
        ));
        let current = fixture.snapshot().await;
        save(
            &fixture.runtime,
            "use_24_hour_time".into(),
            current["use_24_hour_time"].clone(),
            json!(true),
        )
        .unwrap()
        .receive()
        .await
        .unwrap();
        let rows = fixture
            .runtime
            .submit(|services| async move {
                services
                    .executor
                    .execute(
                        "SELECT workspace_id FROM synced_preferences WHERE id = 'use_24_hour_time'"
                            .into(),
                        vec![],
                    )
                    .await
                    .map_err(|error| ServiceError::Failed(error.to_string().into()))
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
        assert_eq!(rows[0]["workspace_id"], "workspace-b");
        assert_eq!(fixture.snapshot().await["use_24_hour_time"].value, true);
    });
}

#[test]
fn synced_preferences_from_another_workspace_are_ignored_and_replaced_on_save() {
    block_on(async {
        let fixture = Fixture::start().await;
        fixture
            .insert(BINDING, json!({"workspace_id": "workspace-a"}), false)
            .await;
        fixture
            .execute(
                "INSERT INTO synced_preferences (id, workspace_id, value_json)
                 VALUES ('theme', 'team-b', '\"dark\"')",
            )
            .await;
        let snapshot = fixture.snapshot().await;
        assert_eq!(snapshot["theme"].source, "Default");
        assert_eq!(snapshot["theme"].value, "system");

        save(
            &fixture.runtime,
            "theme".into(),
            snapshot["theme"].clone(),
            json!("light"),
        )
        .unwrap()
        .receive()
        .await
        .unwrap();
        let current = fixture.snapshot().await;
        assert_eq!(current["theme"].value, "light");
        assert_eq!(current["theme"].source, "Synced");
    });
}

#[test]
fn side_effect_preferences_never_claim_persistence_without_platform_services() {
    block_on(async {
        let fixture = Fixture::start().await;
        let snapshot = fixture.snapshot().await;
        for key in [
            "cloud_sync_enabled",
            "current_stt_model",
            "current_llm_provider",
        ] {
            assert!(matches!(
                save(
                    &fixture.runtime,
                    key.into(),
                    snapshot[key].clone(),
                    json!(true)
                ),
                Err(ServiceError::Unsupported(_))
            ));
        }
        assert_eq!(write_gate("theme"), None);
        assert_eq!(fixture.snapshot().await, snapshot);
    });
}

#[test]
fn settings_locked_by_managed_settings_report_a_managed_source() {
    block_on(async {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(
            directory.path().join("managed_settings.json"),
            br#"{"schema_version":1,"settings":{"telemetry_consent":false,"model_catalog_updates":false}}"#,
        )
        .unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        let fixture = Fixture { directory, runtime };
        let snapshot = fixture.snapshot().await;
        assert_eq!(snapshot["telemetry_consent"].value, false);
        assert_eq!(snapshot["telemetry_consent"].source, "Managed");
        assert_eq!(snapshot["model_catalog_updates"].value, false);
        assert_eq!(snapshot["model_catalog_updates"].source, "Managed");
        assert_eq!(snapshot["crash_reporting_consent"].source, "Default");
    });
}

#[test]
fn settings_watch_omits_unrelated_and_secret_rows() {
    block_on(async {
        let fixture = Fixture::start().await;
        fixture
            .runtime
            .submit(|services| async move {
                services
                    .executor
                    .execute(
                        "DELETE FROM app_settings WHERE id = 'cloudsync_workspace_binding'".into(),
                        vec![],
                    )
                    .await
                    .map_err(|error| ServiceError::Failed(error.to_string().into()))?;
                Ok(())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
        fixture
            .insert("provider_secret", json!("fixture-not-a-real-secret"), false)
            .await;
        fixture
            .insert("export_directory", json!("/fixture"), false)
            .await;
        let watch = watch(&fixture.runtime).unwrap().receive().await.unwrap();
        let rows = watch.snapshots.borrow().rows.clone();
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0]["id"], "export_directory");
        watch.unsubscribe().await.unwrap();
    });
}

#[test]
#[ignore = "Explicit micro-workload; not an application performance comparison"]
fn settings_decode_micro_workload() {
    let mut rows: Vec<Value> = definitions()
        .iter()
        .map(|def| row(&def.key, def.default.clone(), 0))
        .collect();
    rows.push(row(
        LEGACY_SETTINGS,
        json!({"unused_preserved_data": "x".repeat(256 * 1024)}),
        0,
    ));
    let mut elapsed = Vec::with_capacity(1000);
    for _ in 0..1000 {
        let started = Instant::now();
        let result = std::hint::black_box(decode(std::hint::black_box(&rows)).unwrap());
        assert_eq!(result.len(), definitions().len());
        elapsed.push(started.elapsed().as_micros());
    }
    elapsed.sort_unstable();
    eprintln!(
        "settings_decode_micro_workload: profile={} iterations=1000 rows={} legacy_bytes=262144 p50_us={} p95_us={} max_us={}",
        if cfg!(debug_assertions) {
            "debug"
        } else {
            "release"
        },
        rows.len(),
        elapsed[500],
        elapsed[950],
        elapsed[999]
    );
}

#[gpui::test]
fn apply_stored_preferences_waits_for_starting_runtime(cx: &mut gpui::TestAppContext) {
    use std::sync::Mutex;

    use crate::platform::system_settings::{Effect, Installed, SystemSettings};

    struct RecordedEffects(Mutex<Vec<Effect>>);

    impl SystemSettings for RecordedEffects {
        fn apply(&self, effect: Effect) -> Result<()> {
            self.0.lock().unwrap().push(effect);
            Ok(())
        }
    }

    cx.executor().allow_parking();
    let directory = tempfile::tempdir().unwrap();
    let profile = Profile {
        database: directory.path().join("library.sqlite"),
    };
    block_on(async {
        let (runtime, ready) = RuntimeHandle::start(profile.clone()).unwrap();
        ready.receive().await.unwrap();
        runtime
            .submit(|services| async move {
                services
                    .executor
                    .execute(
                        "INSERT INTO synced_preferences (id, value_json, updated_at) VALUES ('theme', '\"dark\"', 'fixture')"
                            .into(),
                        vec![],
                    )
                    .await
                    .map_err(|error| ServiceError::Failed(error.to_string().into()))?;
                services
                    .executor
                    .execute(
                        "INSERT INTO app_settings (id, value_json, updated_at) VALUES ('autostart', 'true', 'fixture')"
                            .into(),
                        vec![],
                    )
                    .await
                    .map_err(|error| ServiceError::Failed(error.to_string().into()))?;
                Ok(())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
        runtime.shutdown().await.unwrap();
    });

    let recorded = Arc::new(RecordedEffects(Mutex::new(Vec::new())));
    let held =
        std::fs::File::create(directory.path().join("com.hyprnote.staging.running.lock")).unwrap();
    held.try_lock().unwrap();
    let (runtime, _ready) = RuntimeHandle::start_with(
        profile,
        desktop_runtime::Startup {
            lock_wait: std::time::Duration::from_secs(30),
            ..desktop_runtime::Startup::shipping(
                directory.path().to_path_buf(),
                "com.hyprnote.staging",
            )
        },
    )
    .unwrap();
    let mut status = runtime.startup();
    wait_until(cx.executor(), "the runtime wait for its lock", || {
        *status.borrow_and_update() == desktop_runtime::StartupStatus::WaitingForLock
    });
    assert!(matches!(
        *runtime.state().borrow(),
        desktop_runtime::RuntimeState::Starting
    ));
    cx.update(|cx| {
        cx.set_global(Installed(recorded.clone()));
        apply_stored_preferences(&runtime, cx);
    });
    cx.run_until_parked();
    assert!(
        recorded.0.lock().unwrap().is_empty(),
        "preferences applied before runtime became ready"
    );

    drop(held);
    wait_until(cx.executor(), "the stored autostart side effect", || {
        recorded
            .0
            .lock()
            .unwrap()
            .contains(&Effect::LaunchAtLogin(true))
    });
    let effects = recorded.0.lock().unwrap().clone();
    assert!(
        effects.contains(&Effect::LaunchAtLogin(true)),
        "stored autostart side effect was not applied: {effects:?}"
    );
    #[cfg(target_os = "macos")]
    assert!(
        effects.contains(&crate::platform::system_settings::dock_icon(
            "default", "dark", false
        )),
        "stored dark theme did not configure dark dock icon: {effects:?}"
    );
    block_on(runtime.shutdown()).unwrap();
}

#[gpui::test]
fn apply_stored_preferences_updates_locale_state(cx: &mut gpui::TestAppContext) {
    cx.executor().allow_parking();
    let directory = tempfile::tempdir().unwrap();
    let profile = Profile {
        database: directory.path().join("library.sqlite"),
    };
    let (runtime, ready) = RuntimeHandle::start(profile).unwrap();
    block_on(async {
        ready.receive().await.unwrap();
        runtime
            .submit(|services| async move {
                services
                    .executor
                    .execute(
                        "INSERT INTO app_settings (id, value_json, updated_at) VALUES ('ai_language', '\"ko-KR\"', 'fixture')"
                            .into(),
                        vec![],
                    )
                    .await
                    .map_err(|error| ServiceError::Failed(error.to_string().into()))?;
                Ok(())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
    });

    cx.update(|cx| {
        cx.set_global(crate::i18n::LocaleState::default());
        apply_stored_preferences(&runtime, cx);
    });

    wait_until(cx.executor(), "the stored Korean locale applied", || {
        cx.update(|cx| crate::i18n::current_locale(cx)) == "ko"
    });
    assert_eq!(cx.update(|cx| crate::i18n::current_locale(cx)), "ko");
    assert_eq!(
        cx.update(|cx| crate::i18n::t("Main language", cx)),
        "기본 언어"
    );
    cx.update(|cx| crate::i18n::set_locale("en", cx));
    block_on(runtime.shutdown()).unwrap();
}
