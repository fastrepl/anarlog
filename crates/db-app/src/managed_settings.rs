use serde::Deserialize;
use serde_json::Value;
use sqlx::SqlitePool;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

pub const NETWORK_ACCESS: &str = "network_access";
pub const SUPPORTS_DEVICE_ONLY: bool = cfg!(any(target_os = "windows", target_os = "linux"));
const DEVICE_ONLY: &str = "device_only";
const POLICY_FILE: &str = "managed_settings.json";
const MACHINE_ASSETS: [&str; 2] = ["models", "engine"];
const ONLINE_SETTINGS: [&str; 6] = [
    "telemetry_consent",
    "crash_reporting_consent",
    "cloud_sync_enabled",
    "automatic_updates",
    "model_catalog_updates",
    "antigravity_enabled",
];

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ManagedPolicy {
    pub settings: BTreeMap<String, Value>,
    pub machine_dir: Option<PathBuf>,
}

impl ManagedPolicy {
    pub fn is_device_only(&self) -> bool {
        self.settings.contains_key(NETWORK_ACCESS)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ManagedSettings {
    schema_version: u32,
    settings: BTreeMap<String, Value>,
}

fn invalid() -> sqlx::Error {
    sqlx::Error::Protocol("invalid managed settings file".into())
}

fn is_valid_provider_config(value: &Value, expected_type: &str, allow_loopback_http: bool) -> bool {
    value.as_object().is_some_and(|v| {
        v.len() == 3
            && v.get("type").and_then(Value::as_str) == Some(expected_type)
            && v.get("api_key").and_then(Value::as_str) == Some("")
            && v.get("base_url").and_then(Value::as_str).is_some_and(|s| {
                s.len() <= 2048
                    && url::Url::parse(s).is_ok_and(|u| {
                        let scheme_ok = match u.scheme() {
                            "https" => true,
                            "http" if allow_loopback_http => {
                                matches!(u.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))
                            }
                            _ => false,
                        };
                        scheme_ok
                            && u.host_str().is_some()
                            && u.username().is_empty()
                            && u.password().is_none()
                            && u.query().is_none()
                            && u.fragment().is_none()
                    })
            })
    })
}

fn validate(bytes: &[u8]) -> Result<ManagedSettings, sqlx::Error> {
    if bytes.len() > 64 * 1024 {
        return Err(invalid());
    }
    let doc: ManagedSettings = serde_json::from_slice(bytes).map_err(|_| invalid())?;
    if doc.schema_version != 1 {
        return Err(invalid());
    }
    let is_device_only = doc.settings.contains_key(NETWORK_ACCESS);
    for (key, value) in &doc.settings {
        let valid = match key.as_str() {
            "telemetry_consent"
            | "crash_reporting_consent"
            | "cloud_sync_enabled"
            | "automatic_updates"
            | "model_catalog_updates"
            | "antigravity_enabled" => value == &Value::Bool(false),
            "intelligence_disabled"
            | "auto_start_scheduled_meetings"
            | "auto_pre_meeting_brief"
            | "save_recordings" => value.is_boolean(),
            "current_llm_provider" if is_device_only => value == "local",
            "current_stt_provider" if is_device_only => value == "local_file",
            "current_llm_provider" => value.as_str().is_some_and(|s| {
                matches!(
                    s,
                    "" | "custom"
                        | "ollama"
                        | "lmstudio"
                        | "unsloth"
                        | "apple_foundation"
                        | "mistral"
                        | "azure_openai"
                        | "azure_ai"
                )
            }),
            NETWORK_ACCESS => SUPPORTS_DEVICE_ONLY && value == DEVICE_ONLY,
            "current_llm_model" => value.as_str().is_some_and(|s| s.len() <= 200),
            "audio_retention" => value.as_str().is_some_and(|s| {
                matches!(
                    s,
                    "none" | "oneDay" | "threeDays" | "oneWeek" | "oneMonth" | "forever"
                )
            }),
            "current_stt_provider" => value.as_str().is_some_and(|s| {
                matches!(
                    s,
                    "custom"
                        | "soniqo"
                        | "apple_speech"
                        | "local_file"
                        | "mistral"
                        | "gladia"
                        | "speechmatics"
                        | "azure_speech"
                        | "nvidia"
                )
            }),
            "current_stt_model" => value
                .as_str()
                .is_some_and(|s| !s.is_empty() && s.trim() == s && s.len() <= 200),
            key if is_device_only && (key == "stt:custom" || key.starts_with("ai_provider:")) => {
                false
            }
            "stt:custom"
            | "ai_provider:stt:custom"
            | "ai_provider:stt:mistral"
            | "ai_provider:stt:gladia"
            | "ai_provider:stt:speechmatics"
            | "ai_provider:stt:azure_speech" => is_valid_provider_config(value, "stt", false),
            "ai_provider:stt:nvidia" => is_valid_provider_config(value, "stt", true),
            "ai_provider:llm:custom"
            | "ai_provider:llm:mistral"
            | "ai_provider:llm:azure_openai"
            | "ai_provider:llm:azure_ai" => is_valid_provider_config(value, "llm", false),
            "ai_provider:llm:ollama" | "ai_provider:llm:lmstudio" | "ai_provider:llm:unsloth" => {
                is_valid_provider_config(value, "llm", true)
            }
            _ => false,
        };
        if !valid {
            return Err(invalid());
        }
    }
    let retention_none =
        doc.settings.get("audio_retention").and_then(Value::as_str) == Some("none");
    let stt_provider = doc
        .settings
        .get("current_stt_provider")
        .and_then(Value::as_str);
    let stt_model = doc
        .settings
        .get("current_stt_model")
        .and_then(Value::as_str);
    let recordings_off = doc.settings.get("save_recordings") == Some(&Value::Bool(false));
    if is_device_only && (retention_none || recordings_off) {
        return Err(sqlx::Error::Protocol(
            "network_access device_only needs saved recordings: remove save_recordings false and audio_retention none from managed_settings.json".into(),
        ));
    }
    if retention_none
        && (matches!(
            stt_provider,
            Some("local_file" | "speechmatics" | "azure_speech")
        ) || matches!(stt_model, Some("local-file" | "soniqo-parakeet-batch")))
    {
        return Err(invalid());
    }
    Ok(doc)
}

pub fn machine_dir() -> Result<Option<PathBuf>, sqlx::Error> {
    #[cfg(debug_assertions)]
    if let Some(dir) = std::env::var_os("ANARLOG_MACHINE_DIR") {
        return Ok(Some(dir.into()));
    }
    #[cfg(target_os = "windows")]
    {
        anlg_storage::global::machine_dir()
            .map(Some)
            .map_err(sqlx::Error::Io)
    }
    #[cfg(not(target_os = "windows"))]
    Ok(None)
}

pub fn machine_policy() -> Result<Option<ManagedPolicy>, sqlx::Error> {
    machine_policy_in(machine_dir()?.as_deref())
}

pub fn managed_policy(database_dir: &Path) -> Result<ManagedPolicy, sqlx::Error> {
    managed_policy_in(machine_dir()?.as_deref(), database_dir)
}

fn machine_policy_in(machine_dir: Option<&Path>) -> Result<Option<ManagedPolicy>, sqlx::Error> {
    let Some(dir) = machine_dir else {
        return Ok(None);
    };
    Ok(read_machine_settings(dir)?.map(|settings| ManagedPolicy {
        settings: with_implied_settings(settings),
        machine_dir: Some(dir.into()),
    }))
}

fn managed_policy_in(
    machine_dir: Option<&Path>,
    database_dir: &Path,
) -> Result<ManagedPolicy, sqlx::Error> {
    if let Some(policy) = machine_policy_in(machine_dir)? {
        return Ok(policy);
    }
    Ok(ManagedPolicy {
        settings: with_implied_settings(
            read_managed_settings(&database_dir.join(POLICY_FILE))?.unwrap_or_default(),
        ),
        machine_dir: None,
    })
}

fn read_machine_settings(dir: &Path) -> Result<Option<BTreeMap<String, Value>>, sqlx::Error> {
    let file = dir.join(POLICY_FILE);
    if let Some(settings) = read_managed_settings(&file)? {
        return Ok(Some(settings));
    }
    for assets in MACHINE_ASSETS {
        if dir.join(assets).try_exists()? {
            return Err(sqlx::Error::Protocol(format!(
                "{} is missing on a computer prepared for offline use",
                file.display()
            )));
        }
    }
    Ok(None)
}

fn with_implied_settings(mut settings: BTreeMap<String, Value>) -> BTreeMap<String, Value> {
    if settings.contains_key(NETWORK_ACCESS) {
        for key in ONLINE_SETTINGS {
            settings.insert(key.into(), Value::Bool(false));
        }
    }
    settings
}

fn read_managed_settings(path: &Path) -> Result<Option<BTreeMap<String, Value>>, sqlx::Error> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(validate(&bytes)?.settings)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(sqlx::Error::Io(e)),
    }
}

pub async fn apply_managed_settings(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    let files: Vec<(i64, String, String)> = sqlx::query_as("PRAGMA database_list")
        .fetch_all(pool)
        .await?;
    let file = files
        .iter()
        .find(|(_, name, _)| name == "main")
        .map(|(_, _, file)| file.as_str())
        .unwrap_or("");
    if file.is_empty() {
        return Ok(());
    }
    let mut settings = managed_policy(Path::new(file).parent().ok_or_else(invalid)?)?.settings;
    if let Some(legacy) = settings.get("stt:custom").cloned() {
        settings
            .entry("ai_provider:stt:custom".into())
            .or_insert(legacy);
    }
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    sqlx::query("DELETE FROM managed_app_settings")
        .execute(&mut *tx)
        .await?;
    for (id, value) in settings {
        let json = serde_json::to_string(&value).map_err(|_| invalid())?;
        sqlx::query("INSERT INTO app_settings(id,value_json) VALUES(?,?) ON CONFLICT(id) DO UPDATE SET value_json=excluded.value_json,updated_at=strftime('%Y-%m-%dT%H:%M:%fZ','now')")
            .bind(&id).bind(&json).execute(&mut *tx).await?;
        sqlx::query("INSERT INTO managed_app_settings(id,value_json) VALUES(?,?)")
            .bind(id)
            .bind(json)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn secrets_and_unsafe_values_are_rejected() {
        assert!(validate(br#"{"schema_version":1,"settings":{"intelligence_disabled":true,"telemetry_consent":false,"model_catalog_updates":false,"antigravity_enabled":false,"auto_pre_meeting_brief":false}}"#).is_ok());
        for text in [
            r#"{"schema_version":1,"settings":{"telemetry_consent":true}}"#,
            r#"{"schema_version":1,"settings":{"model_catalog_updates":true}}"#,
            r#"{"schema_version":1,"settings":{"antigravity_enabled":true}}"#,
            r#"{"schema_version":1,"settings":{"auto_pre_meeting_brief":"off"}}"#,
            r#"{"schema_version":1,"settings":{"api_key":"secret"}}"#,
            r#"{"schema_version":2,"settings":{}}"#,
            r#"{"schema_version":1,"settings":{"audio_retention":"twoWeeks"}}"#,
            r#"{"schema_version":1,"settings":{"current_stt_provider":"anarlog"}}"#,
            r#"{"schema_version":1,"settings":{"current_llm_provider":"openai"}}"#,
            r#"{"schema_version":1,"settings":{"ai_provider:llm:mistral":{"type":"llm","base_url":"https://api.mistral.ai/v1","api_key":"sk-leak"}}}"#,
            r#"{"schema_version":1,"settings":{"ai_provider:llm:mistral":{"type":"llm","base_url":"http://api.mistral.ai/v1","api_key":""}}}"#,
            r#"{"schema_version":1,"settings":{"ai_provider:llm:ollama":{"type":"llm","base_url":"http://192.168.1.50:11434/v1","api_key":""}}}"#,
            r#"{"schema_version":1,"settings":{"ai_provider:stt:custom":{"type":"stt","base_url":"https://user:pass@stt.example.com/v1","api_key":""}}}"#,
            r#"{"schema_version":1,"settings":{"audio_retention":"none","current_stt_provider":"azure_speech","current_stt_model":"fast-transcription"}}"#,
            r#"{"schema_version":1,"settings":{"audio_retention":"none","current_stt_provider":"soniqo","current_stt_model":"soniqo-parakeet-batch"}}"#,
            r#"{"schema_version":1,"settings":{"audio_retention":"none","current_stt_provider":"soniqo","current_stt_model":"soniqo-parakeet-batch "}}"#,
        ] {
            assert!(
                validate(text.as_bytes()).is_err(),
                "expected error for {text}"
            );
        }
    }

    #[test]
    fn retention_and_eu_or_local_providers_are_accepted() {
        assert!(
            validate(br#"{"schema_version":1,"settings":{"audio_retention":"oneDay","current_stt_provider":"azure_speech","current_stt_model":"fast-transcription","intelligence_disabled":false}}"#).is_ok()
        );

        let valid_eu_local = br#"{
            "schema_version": 1,
            "settings": {
                "telemetry_consent": false,
                "crash_reporting_consent": false,
                "cloud_sync_enabled": false,
                "audio_retention": "none",
                "save_recordings": false,
                "current_stt_provider": "mistral",
                "current_stt_model": "voxtral-mini-2602",
                "ai_provider:stt:mistral": {
                    "type": "stt",
                    "base_url": "https://api.mistral.ai/v1",
                    "api_key": ""
                },
                "current_llm_provider": "custom",
                "current_llm_model": "mistral-large-latest",
                "ai_provider:llm:custom": {
                    "type": "llm",
                    "base_url": "https://bifrost.internal.company.no/v1",
                    "api_key": ""
                },
                "ai_provider:llm:ollama": {
                    "type": "llm",
                    "base_url": "http://127.0.0.1:11434/v1",
                    "api_key": ""
                },
                "ai_provider:stt:nvidia": {
                    "type": "stt",
                    "base_url": "http://localhost:9000",
                    "api_key": ""
                }
            }
        }"#;
        assert!(validate(valid_eu_local).is_ok());
    }

    #[tokio::test]
    async fn legacy_stt_custom_policy_locks_the_url_the_app_reads() {
        let dir = tempfile::tempdir().unwrap();
        let policy = dir.path().join("managed_settings.json");
        let stt = |url: &str| serde_json::json!({ "type": "stt", "base_url": url, "api_key": "" });
        let write = |settings: Value| {
            std::fs::write(
                &policy,
                serde_json::to_vec(
                    &serde_json::json!({ "schema_version": 1, "settings": settings }),
                )
                .unwrap(),
            )
            .unwrap();
        };
        write(serde_json::json!({ "stt:custom": stt("https://stt.internal.eu/v1") }));
        let db = anlg_db_core::Db::connect_local_plain(&dir.path().join("app.db"))
            .await
            .unwrap();
        crate::prepare_schema(&db).await.unwrap();
        let pool = db.pool();
        let locked_url = || async move {
            let json: String = sqlx::query_scalar(
                "SELECT value_json FROM app_settings WHERE id='ai_provider:stt:custom'",
            )
            .fetch_one(pool)
            .await
            .unwrap();
            serde_json::from_str::<Value>(&json).unwrap()
        };
        assert_eq!(locked_url().await, stt("https://stt.internal.eu/v1"));
        assert!(
            sqlx::query(
                "UPDATE app_settings SET value_json='{}' WHERE id='ai_provider:stt:custom'"
            )
            .execute(pool)
            .await
            .is_err()
        );
        write(serde_json::json!({
            "stt:custom": stt("https://stt.internal.eu/v1"),
            "ai_provider:stt:custom": stt("https://stt.internal.eu/v2"),
        }));
        apply_managed_settings(pool).await.unwrap();
        assert_eq!(locked_url().await, stt("https://stt.internal.eu/v2"));
        let legacy: String =
            sqlx::query_scalar("SELECT value_json FROM app_settings WHERE id='stt:custom'")
                .fetch_one(pool)
                .await
                .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&legacy).unwrap(),
            stt("https://stt.internal.eu/v1")
        );
    }

    #[tokio::test]
    async fn startup_policy_locks_settings_and_survives_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("app.db");
        std::fs::write(
            dir.path().join("managed_settings.json"),
            br#"{"schema_version":1,"settings":{"intelligence_disabled":true,"telemetry_consent":false,"cloud_sync_enabled":false,"audio_retention":"none","ai_provider:llm:custom":{"type":"llm","base_url":"https://llm.internal.eu/v1","api_key":""}}}"#,
        )
        .unwrap();
        let db = anlg_db_core::Db::connect_local_plain(&path).await.unwrap();
        crate::prepare_schema(&db).await.unwrap();
        assert!(
            sqlx::query("UPDATE app_settings SET value_json='true' WHERE id='telemetry_consent'")
                .execute(db.pool())
                .await
                .is_err()
        );
        assert!(
            sqlx::query(
                "UPDATE app_settings SET value_json='\"forever\"' WHERE id='audio_retention'"
            )
            .execute(db.pool())
            .await
            .is_err()
        );
        assert!(
            sqlx::query(
                "UPDATE app_settings SET value_json='{}' WHERE id='ai_provider:llm:custom'"
            )
            .execute(db.pool())
            .await
            .is_err()
        );
        assert!(
            sqlx::query("DELETE FROM app_settings WHERE id='intelligence_disabled'")
                .execute(db.pool())
                .await
                .is_err()
        );
        assert!(
            sqlx::query("UPDATE app_settings SET id='unmanaged' WHERE id='intelligence_disabled'")
                .execute(db.pool())
                .await
                .is_err()
        );
        sqlx::query("UPDATE app_settings SET value_json='true' WHERE id='intelligence_disabled'")
            .execute(db.pool())
            .await
            .unwrap();
        db.pool().close().await;
        let db = anlg_db_core::Db::connect_local_plain(&path).await.unwrap();
        crate::prepare_schema(&db).await.unwrap();
        let disabled: String = sqlx::query_scalar(
            "SELECT value_json FROM app_settings WHERE id='intelligence_disabled'",
        )
        .fetch_one(db.pool())
        .await
        .unwrap();
        assert_eq!(disabled, "true");
        let retention: String =
            sqlx::query_scalar("SELECT value_json FROM app_settings WHERE id='audio_retention'")
                .fetch_one(db.pool())
                .await
                .unwrap();
        assert_eq!(retention, r#""none""#);
        std::fs::write(
            dir.path().join("managed_settings.json"),
            br#"{"schema_version":1,"settings":{"intelligence_disabled":false}}"#,
        )
        .unwrap();
        apply_managed_settings(db.pool()).await.unwrap();
        let disabled: String = sqlx::query_scalar(
            "SELECT value_json FROM app_settings WHERE id='intelligence_disabled'",
        )
        .fetch_one(db.pool())
        .await
        .unwrap();
        assert_eq!(disabled, "false");
        sqlx::query("UPDATE app_settings SET value_json='true' WHERE id='telemetry_consent'")
            .execute(db.pool())
            .await
            .unwrap();
        assert!(
            sqlx::query("DELETE FROM app_settings WHERE id='intelligence_disabled'")
                .execute(db.pool())
                .await
                .is_err()
        );
        std::fs::write(dir.path().join("managed_settings.json"), b"malformed").unwrap();
        assert!(apply_managed_settings(db.pool()).await.is_err());
        assert!(
            sqlx::query("DELETE FROM app_settings WHERE id='intelligence_disabled'")
                .execute(db.pool())
                .await
                .is_err()
        );
    }

    #[cfg(any(target_os = "windows", target_os = "linux"))]
    #[test]
    fn device_only_locks_online_settings_and_refuses_other_destinations() {
        let policy = |settings: &str| {
            validate(format!(r#"{{"schema_version":1,"settings":{{{settings}}}}}"#).as_bytes())
        };
        for rejected in [
            r#""network_access":"company""#,
            r#""network_access":null"#,
            r#""network_access":"device_only","current_llm_provider":"ollama""#,
            r#""network_access":"device_only","current_llm_provider":"""#,
            r#""network_access":"device_only","current_stt_provider":"custom""#,
            r#""network_access":"device_only","current_stt_provider":"apple_speech""#,
            r#""network_access":"device_only","audio_retention":"none""#,
            r#""network_access":"device_only","save_recordings":false"#,
            r#""network_access":"device_only","save_recordings":false,"audio_retention":"oneDay""#,
            r#""network_access":"device_only","ai_provider:llm:ollama":{"type":"llm","base_url":"http://127.0.0.1:11434/v1","api_key":""}"#,
        ] {
            assert!(policy(rejected).is_err(), "{rejected}");
        }
        let accepted = policy(
            r#""network_access":"device_only","current_stt_provider":"local_file","current_llm_provider":"local","save_recordings":true"#,
        )
        .unwrap();
        let settings = with_implied_settings(accepted.settings);
        for key in ONLINE_SETTINGS {
            assert_eq!(settings[key], Value::Bool(false), "{key}");
        }
    }

    #[cfg(any(target_os = "windows", target_os = "linux"))]
    #[test]
    fn a_prepared_computer_never_falls_back_to_online() {
        let root = tempfile::tempdir().unwrap();
        let machine = root.path().join("Program Files/Anarlog");
        let profile = root.path().join("profile");
        std::fs::create_dir_all(&profile).unwrap();
        let load = || managed_policy_in(Some(&machine), &profile);
        assert_eq!(load().unwrap(), ManagedPolicy::default());

        std::fs::create_dir_all(machine.join("models")).unwrap();
        assert!(load().is_err());

        std::fs::write(
            machine.join(POLICY_FILE),
            r#"{"schema_version":1,"settings":{"network_access":"device_only"}}"#,
        )
        .unwrap();
        std::fs::write(
            profile.join(POLICY_FILE),
            r#"{"schema_version":1,"settings":{"save_recordings":true}}"#,
        )
        .unwrap();
        let policy = load().unwrap();
        assert!(policy.is_device_only() && policy.machine_dir.is_some());
        assert!(!policy.settings.contains_key("save_recordings"));

        std::fs::write(machine.join(POLICY_FILE), "{").unwrap();
        assert!(load().is_err());
    }

    #[cfg(any(target_os = "windows", target_os = "linux"))]
    #[tokio::test]
    async fn notes_made_on_a_device_only_computer_stay_on_the_device() {
        let dir = tempfile::tempdir().unwrap();
        let policy = dir.path().join(POLICY_FILE);
        std::fs::write(
            &policy,
            r#"{"schema_version":1,"settings":{"network_access":"device_only"}}"#,
        )
        .unwrap();
        let db = anlg_db_core::Db::connect_local_plain(&dir.path().join("app.db"))
            .await
            .unwrap();
        crate::prepare_schema(&db).await.unwrap();
        let device = crate::ensure_device_home(db.pool()).await.unwrap();
        let mut conn = db.pool().acquire().await.unwrap();
        let home = crate::resolve_note_home(&mut conn, Default::default()).await;
        assert_eq!(home.unwrap(), device);

        sqlx::query(
            "INSERT INTO app_settings (id, value_json) VALUES ('cloudsync_workspace_binding', '{\"workspace_id\":\"personal\"}') ON CONFLICT(id) DO UPDATE SET value_json=excluded.value_json",
        )
        .execute(&mut *conn)
        .await
        .unwrap();
        let home = crate::resolve_note_home(&mut conn, Default::default()).await;
        assert_eq!(home.unwrap(), device);
        drop(conn);

        std::fs::remove_file(&policy).unwrap();
        apply_managed_settings(db.pool()).await.unwrap();
        let mut conn = db.pool().acquire().await.unwrap();
        let home = crate::resolve_note_home(&mut conn, Default::default()).await;
        assert_eq!(home.unwrap(), "personal");
        let sync: String =
            sqlx::query_scalar("SELECT value_json FROM app_settings WHERE id='cloud_sync_enabled'")
                .fetch_one(&mut *conn)
                .await
                .unwrap();
        assert_eq!(sync, "false");
    }
}
