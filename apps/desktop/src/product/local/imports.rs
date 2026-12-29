use std::{io::Read, path::PathBuf, sync::Arc};

use anlg_db_execute::TransactionStatement;
use desktop_runtime::{CancellationToken, Result, RuntimeHandle};
use gpui::{App, Global};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::{data, failure};
use crate::editor::document::Refusal;

const IMPORTER_VERSION: i64 = 2;
pub const EXTENSIONS: &[&str] = &["csv", "json", "md", "markdown", "srt", "txt", "vtt"];
pub const DOCUMENTATION_URL: &str = "https://docs.anarlog.so/imports";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direct {
    Cli,
    McpOauth,
    NangoOauth,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Provider {
    pub id: &'static str,
    pub name: &'static str,
    pub direct: Option<Direct>,
    pub nango: Option<&'static str>,
    native_names: &'static [&'static str],
    bundle_ids: &'static [&'static str],
    always: bool,
}

impl Provider {
    pub fn connected(&self) -> bool {
        self.direct.is_some()
    }

    pub fn icon(&self) -> Option<&'static str> {
        match self.id {
            "google-meet" => Some("product/GoogleMeet.png"),
            _ => None,
        }
    }
}

const fn provider(
    id: &'static str,
    name: &'static str,
    direct: Option<Direct>,
    native_names: &'static [&'static str],
    bundle_ids: &'static [&'static str],
) -> Provider {
    Provider {
        id,
        name,
        direct,
        nango: None,
        native_names,
        bundle_ids,
        always: false,
    }
}

const fn nango(
    id: &'static str,
    name: &'static str,
    native_names: &'static [&'static str],
    bundle_ids: &'static [&'static str],
) -> Provider {
    Provider {
        id,
        name,
        direct: Some(Direct::NangoOauth),
        nango: Some(id),
        native_names,
        bundle_ids,
        always: false,
    }
}

const MCP: Option<Direct> = Some(Direct::McpOauth);

pub const PROVIDERS: &[Provider] = &[
    provider(
        "granola",
        "Granola",
        MCP,
        &["Granola"],
        &["com.granola.app", "com.getgranola.app"],
    ),
    provider("circleback", "Circleback", MCP, &["Circleback"], &[]),
    provider(
        "fireflies",
        "Fireflies.ai",
        MCP,
        &["Fireflies", "Fireflies.ai"],
        &[],
    ),
    provider("krisp", "Krisp", MCP, &["Krisp"], &["ai.krisp.krispMac"]),
    nango("fathom", "Fathom", &["Fathom"], &["Fathom"]),
    provider("read-ai", "Read AI", MCP, &["Read AI"], &[]),
    nango(
        "notion",
        "Notion AI Meeting Notes",
        &["Notion"],
        &["notion.id", "notion"],
    ),
    provider("fellow", "Fellow", MCP, &["Fellow"], &[]),
    provider("tactiq", "Tactiq", MCP, &[], &[]),
    provider("grain", "Grain", None, &["Grain"], &[]),
    provider("otter", "Otter.ai", None, &["Otter", "Otter.ai"], &[]),
    provider("tldv", "tl;dv", None, &["tl;dv", "tldv"], &[]),
    provider("meetgeek", "MeetGeek", None, &["MeetGeek"], &[]),
    provider("avoma", "Avoma", None, &[], &[]),
    provider("gong", "Gong", None, &[], &[]),
    provider(
        "clari-copilot",
        "Clari Copilot",
        None,
        &["Clari Copilot", "Wingman"],
        &[],
    ),
    provider(
        "jiminny",
        "Jiminny",
        MCP,
        &["Jiminny", "Jiminny Sidekick"],
        &[],
    ),
    provider("supernormal", "Supernormal", None, &["Supernormal"], &[]),
    provider(
        "plaud",
        "Plaud",
        Some(Direct::Cli),
        &["Plaud", "Plaud Desktop"],
        &["ai.plaud.desktop.plaud"],
    ),
    provider(
        "pocket",
        "Pocket",
        MCP,
        &["Pocket", "Pocket Desktop", "Pocket AI"],
        &["com.openvisionengineering.pocket-desktop-app"],
    ),
    nango(
        "zoom",
        "Zoom",
        &["zoom.us", "Zoom", "Zoom Workplace"],
        &["us.zoom.xos"],
    ),
    nango(
        "microsoft-teams",
        "Microsoft Teams",
        &["Microsoft Teams", "Microsoft Teams (work or school)"],
        &["com.microsoft.teams", "com.microsoft.teams2"],
    ),
    Provider {
        always: true,
        ..nango("google-meet", "Google Meet", &["Google Meet"], &[])
    },
    nango(
        "webex",
        "Webex",
        &["Webex", "Cisco Webex Meetings"],
        &["com.cisco.webex", "com.webex"],
    ),
    provider("sembly", "Sembly", None, &["Sembly"], &[]),
    provider("notta", "Notta", None, &["Notta"], &[]),
    provider("bluedot", "Bluedot", None, &[], &[]),
    provider("jamie", "Jamie", None, &["Jamie"], &["com.jamie.app"]),
    provider(
        "chatgpt-record",
        "ChatGPT Record",
        None,
        &["ChatGPT"],
        &["com.openai.chat", "com.openai.chatgpt"],
    ),
    provider(
        "slack-huddles",
        "Slack Huddles",
        None,
        &["Slack"],
        &["com.tinyspeck.slackmacgap"],
    ),
    provider(
        "limitless",
        "Limitless / Rewind",
        None,
        &["Limitless", "Rewind"],
        &["ai.limitless.desktop", "com.memoryvault.MemoryVault"],
    ),
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstalledApp {
    pub id: String,
    pub name: String,
}

pub trait InstalledApps: Send + Sync {
    fn list(&self) -> Result<Vec<InstalledApp>>;
}

#[derive(Clone)]
pub struct InstalledAppsOverride(pub Arc<dyn InstalledApps>);

impl Global for InstalledAppsOverride {}

pub fn installed_apps(cx: &App) -> Arc<dyn InstalledApps> {
    cx.try_global::<InstalledAppsOverride>()
        .map(|installed| installed.0.clone())
        .unwrap_or_else(|| Arc::new(SystemApps))
}

pub struct SystemApps;

impl InstalledApps for SystemApps {
    fn list(&self) -> Result<Vec<InstalledApp>> {
        if !cfg!(target_os = "macos") {
            return Ok(Vec::new());
        }
        let mut roots = vec![PathBuf::from("/Applications")];
        if let Some(home) = std::env::var_os("HOME") {
            roots.push(PathBuf::from(home).join("Applications"));
        }
        let mut apps = Vec::new();
        while let Some(directory) = roots.pop() {
            let Ok(entries) = std::fs::read_dir(&directory) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if !path.is_dir() {
                    continue;
                }
                match path.extension().and_then(|value| value.to_str()) {
                    Some("app") => {
                        if let Some(name) = path.file_stem().and_then(|value| value.to_str()) {
                            apps.push(InstalledApp {
                                id: name.to_owned(),
                                name: name.to_owned(),
                            });
                        }
                    }
                    _ => roots.push(path),
                }
            }
        }
        Ok(apps)
    }
}

fn normalize(value: &str) -> String {
    let lower = value.trim().to_lowercase();
    let lower = lower.strip_suffix(".app").unwrap_or(&lower);
    lower
        .split(|character: char| !character.is_ascii_alphanumeric())
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn detect(installed: &[InstalledApp]) -> Vec<&'static Provider> {
    let installed = installed
        .iter()
        .map(|app| (app.id.to_lowercase(), normalize(&app.name)))
        .collect::<Vec<_>>();
    let mut providers = PROVIDERS
        .iter()
        .filter(|provider| {
            provider.always
                || installed.iter().any(|(id, name)| {
                    provider
                        .native_names
                        .iter()
                        .any(|native| *name == normalize(native))
                        || provider
                            .bundle_ids
                            .iter()
                            .any(|bundle| *id == bundle.to_lowercase())
                })
        })
        .collect::<Vec<_>>();
    providers.sort_by_key(|provider| (!provider.connected(), provider.name.to_lowercase()));
    providers
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ImportResult {
    pub discovered: i64,
    pub imported: i64,
    pub matched: i64,
    pub conflicts: i64,
    pub errors: i64,
    pub too_large: Vec<String>,
    pub too_nested: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportRun {
    pub provider_id: String,
    pub result: ImportResult,
}

#[derive(Clone, Debug)]
pub struct TextFile {
    pub path: String,
    pub content: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Connection,
    Export,
}

pub async fn history(runtime: &RuntimeHandle) -> Result<Vec<ImportRun>> {
    let rows = runtime
        .read(CancellationToken::new(), |services| async move {
            services
                .executor
                .execute(
                    "SELECT source_root, imported_count, matched_count, conflict_count, error_count, discovered_count FROM migration_import_runs WHERE source_root LIKE 'meeting-import:%' ORDER BY started_at DESC LIMIT 20".into(),
                    vec![],
                )
                .await
                .map_err(failure)
        })?
        .receive()
        .await?;
    Ok(rows
        .iter()
        .map(|row| ImportRun {
            provider_id: row["source_root"]
                .as_str()
                .unwrap_or_default()
                .trim_start_matches("meeting-import:")
                .to_owned(),
            result: ImportResult {
                discovered: row["discovered_count"].as_i64().unwrap_or(0),
                imported: row["imported_count"].as_i64().unwrap_or(0),
                matched: row["matched_count"].as_i64().unwrap_or(0),
                conflicts: row["conflict_count"].as_i64().unwrap_or(0),
                errors: row["error_count"].as_i64().unwrap_or(0),
                too_large: Vec::new(),
                too_nested: Vec::new(),
            },
        })
        .collect())
}

pub async fn known_ids(runtime: &RuntimeHandle, provider: &str) -> Result<Vec<String>> {
    let provider = provider.to_owned();
    let rows = runtime
        .read(CancellationToken::new(), move |services| async move {
            services
                .executor
                .execute(
                    "SELECT external_event_id FROM sessions WHERE external_provider = ? AND external_event_id <> '' AND deleted_at IS NULL".into(),
                    vec![json!(provider)],
                )
                .await
                .map_err(failure)
        })?
        .receive()
        .await?;
    Ok(rows
        .iter()
        .filter_map(|row| row["external_event_id"].as_str().map(str::to_owned))
        .collect())
}

pub fn read_files(paths: Vec<PathBuf>) -> Result<Vec<TextFile>> {
    if paths.is_empty() || paths.len() > 1000 {
        return Err(failure("Select between 1 and 1,000 files"));
    }
    let mut total = 0;
    paths
        .into_iter()
        .map(|path| {
            let metadata = std::fs::metadata(&path).map_err(failure)?;
            total += metadata.len();
            if !metadata.is_file() || metadata.len() > 20 * 1024 * 1024 || total > 100 * 1024 * 1024
            {
                return Err(failure("Import exceeds 20 MB per file or 100 MB total"));
            }
            let mut content = String::new();
            std::fs::File::open(&path)
                .map_err(failure)?
                .take(20 * 1024 * 1024)
                .read_to_string(&mut content)
                .map_err(failure)?;
            Ok(TextFile {
                path: path.display().to_string(),
                content,
            })
        })
        .collect()
}

pub async fn run(
    runtime: &RuntimeHandle,
    provider: &str,
    files: Vec<TextFile>,
    mode: Mode,
) -> Result<ImportResult> {
    let mut totals = ImportResult::default();
    if files.is_empty() {
        return match mode {
            Mode::Connection => Ok(totals),
            Mode::Export => Err(failure("Select at least one export file")),
        };
    }
    let run_id = uuid::Uuid::new_v4().to_string();
    let source_kind = format!(
        "meeting-{}:{provider}",
        match mode {
            Mode::Connection => "connection",
            Mode::Export => "export",
        }
    );
    transaction(
        runtime,
        vec![data::statement(
            "INSERT INTO migration_import_runs (id, importer_version, source_root, dry_run, status) VALUES (?, ?, ?, 0, 'running')",
            vec![json!(run_id), json!(IMPORTER_VERSION), json!(format!("meeting-import:{provider}"))],
        )],
    )
    .await?;
    for (index, file) in files.into_iter().enumerate() {
        let item = format!("{run_id}:item:{index}");
        let sha = sha256(&file.content);
        if let Some(prior) = prior_import(runtime, &file.path, &source_kind, &sha).await? {
            totals.discovered += prior;
            totals.matched += prior;
            transaction(runtime, vec![data::statement(
                "INSERT INTO migration_import_items (id, run_id, source_path, source_kind, source_sha256, status, discovered_count, imported_count, matched_count, completed_at) VALUES (?, ?, ?, ?, ?, 'unchanged', ?, 0, ?, strftime('%Y-%m-%dT%H:%M:%fZ','now'))",
                vec![json!(item), json!(run_id), json!(file.path), json!(source_kind), json!(sha), json!(prior), json!(prior)],
            )]).await?;
            continue;
        }
        match import_file(
            runtime,
            provider,
            &run_id,
            &item,
            &file,
            &sha,
            &source_kind,
            mode,
            &mut totals,
        )
        .await
        {
            Ok(result) => {
                totals.discovered += result.discovered;
                totals.imported += result.imported;
                totals.matched += result.matched;
                totals.conflicts += result.conflicts;
            }
            Err(error) => {
                totals.discovered += 1;
                totals.errors += 1;
                transaction(runtime, vec![data::statement(
                    "INSERT INTO migration_import_items (id, run_id, source_path, source_kind, source_sha256, status, discovered_count, skipped_count, error, completed_at) VALUES (?, ?, ?, ?, ?, 'error', 1, 1, ?, strftime('%Y-%m-%dT%H:%M:%fZ','now'))",
                    vec![json!(item), json!(run_id), json!(file.path), json!(source_kind), json!(sha), json!(error.to_string())],
                )]).await?;
            }
        }
    }
    let status = if totals.errors > 0 {
        "completed_with_issues"
    } else if totals.conflicts > 0 {
        "completed_with_conflicts"
    } else {
        "completed"
    };
    transaction(runtime, vec![data::statement(
        "UPDATE migration_import_runs SET status = ?, discovered_count = ?, imported_count = ?, matched_count = ?, skipped_count = ?, conflict_count = ?, error_count = ?, completed_at = strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE id = ?",
        vec![json!(status), json!(totals.discovered), json!(totals.imported), json!(totals.matched), json!(totals.errors), json!(totals.conflicts), json!(totals.errors), json!(run_id)],
    )]).await?;
    Ok(totals)
}

async fn import_file(
    runtime: &RuntimeHandle,
    provider: &str,
    run_id: &str,
    item: &str,
    file: &TextFile,
    sha: &str,
    source_kind: &str,
    mode: Mode,
    totals: &mut ImportResult,
) -> Result<ImportResult> {
    let path = std::path::Path::new(&file.path);
    let extension = path
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or("")
        .to_lowercase();
    let title = path
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or("Imported meeting");
    let mut meetings = match mode {
        Mode::Connection => data::parse(&extension, title, &file.content)?,
        Mode::Export => {
            data::parse_file(&extension, title, &file.content, &CancellationToken::new())?
        }
    };
    if let Some(refusal) = data::markdown_refusal(&extension, &meetings) {
        let (files, reason) = match refusal {
            Refusal::TooLarge => (
                &mut totals.too_large,
                "The converted note is too large to open",
            ),
            Refusal::TooNested => (
                &mut totals.too_nested,
                "The converted note is nested too deeply to open",
            ),
        };
        files.push(data::file_name(path));
        return Err(failure(reason));
    }
    let external = external_ids(&extension, &file.content, meetings.len());
    let mut targets = Vec::new();
    for (index, meeting) in meetings.iter_mut().enumerate() {
        let external = external.get(index).cloned().flatten();
        let identity = external
            .clone()
            .unwrap_or_else(|| format!("{}#{index}", file.path));
        let id = format!(
            "meeting-import:{}",
            sha256(&format!("{provider}:{identity}"))
        );
        rebind(meeting, &id, provider, external.as_deref().unwrap_or(""));
        targets.push(id);
    }
    let existing = existing_ids(runtime, targets.clone()).await?;
    let new = meetings
        .into_iter()
        .zip(&targets)
        .filter(|(_, id)| !existing.contains(*id))
        .map(|(meeting, _)| meeting)
        .collect::<Vec<_>>();
    let imported = new.len() as i64;
    if !new.is_empty() {
        data::import_meetings(runtime, new, CancellationToken::new()).await?;
    }
    let existing_count = targets.len() as i64 - imported;
    let (matched, conflicts) = match mode {
        Mode::Connection => (existing_count, 0),
        Mode::Export => (0, existing_count),
    };
    let mut statements = vec![data::statement(
        "INSERT INTO migration_import_items (id, run_id, source_path, source_kind, source_sha256, status, discovered_count, imported_count, matched_count, skipped_count, conflict_count, error, completed_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, 0, ?, '', strftime('%Y-%m-%dT%H:%M:%fZ','now'))",
        vec![
            json!(item),
            json!(run_id),
            json!(file.path),
            json!(source_kind),
            json!(sha),
            json!(if conflicts > 0 {
                "conflict"
            } else {
                "complete"
            }),
            json!(targets.len()),
            json!(imported),
            json!(matched),
            json!(conflicts),
        ],
    )];
    for id in &targets {
        let status = match (existing.contains(id), mode) {
            (false, _) => "inserted",
            (true, Mode::Connection) => "matched",
            (true, Mode::Export) => "conflict",
        };
        statements.push(data::statement(
            "INSERT INTO migration_import_targets (id, run_id, item_id, source_path, source_kind, table_name, target_id, status) VALUES (?, ?, ?, ?, ?, 'sessions', ?, ?)",
            vec![json!(format!("{item}:session:{id}")), json!(run_id), json!(item), json!(file.path), json!(source_kind), json!(id), json!(status)],
        ));
    }
    transaction(runtime, statements).await?;
    Ok(ImportResult {
        discovered: targets.len() as i64,
        imported,
        matched,
        conflicts,
        errors: 0,
        too_large: Vec::new(),
        too_nested: Vec::new(),
    })
}

fn rebind(meeting: &mut data::CanonicalMeeting, id: &str, provider: &str, external: &str) {
    meeting.session["id"] = json!(id);
    meeting.session["external_provider"] = json!(provider);
    meeting.session["external_event_id"] = json!(external);
    for row in meeting
        .documents
        .iter_mut()
        .chain(meeting.transcripts.iter_mut())
        .chain(meeting.participants.iter_mut())
    {
        row["session_id"] = json!(id);
    }
    if let Some(document) = meeting.documents.first_mut() {
        document["id"] = json!(id);
    }
}

fn external_ids(extension: &str, content: &str, count: usize) -> Vec<Option<String>> {
    const KEYS: &[&str] = &[
        "id",
        "meeting_id",
        "meetingId",
        "transcript_id",
        "transcriptId",
        "document_id",
        "documentId",
        "call_id",
        "callId",
        "recording_id",
        "recordingId",
        "conversation_id",
        "conversationId",
        "uuid",
    ];
    let records = (extension == "json")
        .then(|| serde_json::from_str::<Value>(content).ok())
        .flatten()
        .map(|value| match value {
            Value::Array(items) => items,
            value => [
                "meetings",
                "conversations",
                "documents",
                "notes",
                "recordings",
                "results",
                "items",
                "data",
            ]
            .iter()
            .find_map(|key| value[*key].as_array().cloned())
            .unwrap_or_else(|| vec![value]),
        })
        .unwrap_or_default();
    if records.len() != count {
        return vec![None; count];
    }
    records
        .iter()
        .map(|record| {
            KEYS.iter().find_map(|key| match &record[*key] {
                Value::String(text) if !text.trim().is_empty() => Some(text.trim().to_owned()),
                Value::Number(number) => Some(number.to_string()),
                _ => None,
            })
        })
        .collect()
}

async fn prior_import(
    runtime: &RuntimeHandle,
    path: &str,
    kind: &str,
    sha: &str,
) -> Result<Option<i64>> {
    let params = vec![
        json!(path),
        json!(kind),
        json!(sha),
        json!(IMPORTER_VERSION),
    ];
    let rows = runtime
        .read(CancellationToken::new(), move |services| async move {
            services.executor.execute(
                "SELECT item.discovered_count FROM migration_import_items AS item JOIN migration_import_runs AS run ON run.id = item.run_id WHERE item.source_path = ? AND item.source_kind = ? AND item.source_sha256 = ? AND item.status IN ('complete', 'unchanged', 'conflict') AND run.importer_version = ? AND run.dry_run = 0 ORDER BY item.created_at DESC LIMIT 1".into(),
                params,
            ).await.map_err(failure)
        })?
        .receive()
        .await?;
    Ok(rows
        .first()
        .and_then(|row| row["discovered_count"].as_i64()))
}

async fn existing_ids(
    runtime: &RuntimeHandle,
    ids: Vec<String>,
) -> Result<std::collections::HashSet<String>> {
    if ids.is_empty() {
        return Ok(Default::default());
    }
    let sql = format!(
        "SELECT id FROM sessions WHERE id IN ({})",
        vec!["?"; ids.len()].join(",")
    );
    let rows = runtime
        .read(CancellationToken::new(), move |services| async move {
            services
                .executor
                .execute(sql, ids.into_iter().map(Value::String).collect())
                .await
                .map_err(failure)
        })?
        .receive()
        .await?;
    Ok(rows
        .iter()
        .filter_map(|row| row["id"].as_str().map(str::to_owned))
        .collect())
}

async fn transaction(runtime: &RuntimeHandle, statements: Vec<TransactionStatement>) -> Result<()> {
    runtime
        .submit(move |services| async move {
            services
                .executor
                .execute_transaction(statements)
                .await
                .map_err(failure)?;
            Ok(())
        })?
        .receive()
        .await
}

fn sha256(value: &str) -> String {
    Sha256::digest(value.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use desktop_runtime::Profile;

    use super::*;
    use crate::editor::document::{Document, NodeRef};

    #[test]
    fn detection_matches_names_and_bundle_ids_and_always_offers_google_meet() {
        let app = |id: &str, name: &str| InstalledApp {
            id: id.into(),
            name: name.into(),
        };
        let found = detect(&[
            app("ai.krisp.krispMac", "Krisp Desktop"),
            app("x", "Otter.app"),
        ])
        .iter()
        .map(|provider| provider.id)
        .collect::<Vec<_>>();
        assert_eq!(found, ["google-meet", "krisp", "otter"]);
    }

    #[test]
    fn repeated_imports_keep_one_session_per_meeting() {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(async {
            ready.receive().await.unwrap();
            let file = |content: &str| TextFile {
                path: "oauth://fathom/m1.json".into(),
                content: content.into(),
            };
            let first = run(
                &runtime,
                "fathom",
                vec![file(r#"{"id":"m1","title":"Sync","notes":"a"}"#)],
                Mode::Connection,
            )
            .await
            .unwrap();
            assert_eq!((first.imported, first.matched), (1, 0));
            let same = run(
                &runtime,
                "fathom",
                vec![file(r#"{"id":"m1","title":"Sync","notes":"a"}"#)],
                Mode::Connection,
            )
            .await
            .unwrap();
            let edited = run(
                &runtime,
                "fathom",
                vec![file(r#"{"id":"m1","title":"Sync","notes":"b"}"#)],
                Mode::Export,
            )
            .await
            .unwrap();
            assert_eq!((same.imported, same.matched), (0, 1));
            assert_eq!((edited.imported, edited.conflicts), (0, 1));
            assert_eq!(known_ids(&runtime, "fathom").await.unwrap(), ["m1"]);
            assert_eq!(history(&runtime).await.unwrap().len(), 3);
            runtime.shutdown().await.unwrap();
        });
    }

    #[test]
    fn a_markdown_note_too_large_to_open_is_refused_and_smaller_files_still_import() {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        let write = |name: &str, content: &str| {
            let path = directory.path().join(name);
            std::fs::write(&path, content).unwrap();
            path
        };
        let content = "***\n".repeat(250_000);
        let half = content.len() / 2;
        let small = write("small.md", "Kept");
        let large = write("large.md", &content);
        let parts = [
            write("part-1.md", &content[..half]),
            write("part-2.md", &content[half..]),
        ];
        futures::executor::block_on(async {
            ready.receive().await.unwrap();
            let stored = async || {
                runtime
                    .read_rows(
                        "SELECT (SELECT count(*) FROM sessions) AS notes, (SELECT count(*) FROM session_documents) AS documents".into(),
                        vec![],
                    )
                    .unwrap()
                    .receive()
                    .await
                    .unwrap()[0]
                    .clone()
            };
            let import = async |paths: &[PathBuf]| {
                run(
                    &runtime,
                    "granola",
                    read_files(paths.to_vec()).unwrap(),
                    Mode::Export,
                )
                .await
                .unwrap()
            };

            let error = data::import_files(
                &runtime,
                vec![small.clone(), large.clone()],
                CancellationToken::new(),
            )
            .await
            .unwrap_err();
            assert!(error.to_string().contains("large.md"), "{error}");
            assert_eq!(stored().await, json!({"notes": 0, "documents": 0}));

            let mixed = import(&[large.clone(), small]).await;
            assert_eq!((mixed.imported, mixed.errors), (1, 1));
            assert_eq!(mixed.too_large, ["large.md"]);
            assert_eq!(stored().await, json!({"notes": 1, "documents": 1}));
            assert_eq!(std::fs::read_to_string(&large).unwrap(), content);

            let retried = import(&parts).await;
            assert_eq!((retried.imported, retried.errors), (2, 0));
            assert_eq!(stored().await, json!({"notes": 3, "documents": 3}));
            runtime.shutdown().await.unwrap();
        });
    }

    #[test]
    fn tasks_finished_in_a_markdown_file_open_as_done() {
        let directory = tempfile::tempdir().unwrap();
        let markdown =
            "- [x] Send agenda\n- [ ] Book room\n  - [X] Ask Mina\n\n> 1. [x] Pay invoice\n";
        let write = |name: &str, content: &str| {
            let path = directory.path().join(name);
            std::fs::write(&path, content).unwrap();
            path
        };
        let paths = vec![
            write("markdown.md", markdown),
            write("json.json", &json!({"notes": markdown}).to_string()),
        ];
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(async {
            ready.receive().await.unwrap();
            data::import_files(&runtime, paths.clone(), CancellationToken::new())
                .await
                .unwrap();
            run(
                &runtime,
                "granola",
                read_files(paths).unwrap(),
                Mode::Export,
            )
            .await
            .unwrap();
            let notes = runtime
                .read_rows(
                    "SELECT s.title, d.body FROM sessions s JOIN session_documents d ON d.session_id = s.id".into(),
                    vec![],
                )
                .unwrap()
                .receive()
                .await
                .unwrap();
            assert_eq!(notes.len(), 4);
            for note in notes {
                fn tasks(node: &NodeRef, found: &mut Vec<(bool, Value)>) {
                    if node.kind() == "taskItem" {
                        found.push((node.task_done(), json!(node.attrs())));
                    }
                    node.children.visit(&mut |child| tasks(child, found));
                }
                let mut found = Vec::new();
                let body = note["body"].as_str().unwrap();
                tasks(&Document::parse(body.into()).unwrap().root, &mut found);
                let open = (false, json!({"checked": false}));
                let checked = if note["title"] == "markdown" {
                    (true, json!({"checked": true, "status": "done"}))
                } else {
                    (false, json!({"checked": true}))
                };
                assert_eq!(found, [checked.clone(), open, checked.clone(), checked]);
            }
            runtime.shutdown().await.unwrap();
        });
    }

    #[test]
    fn a_markdown_note_nested_too_deeply_to_open_is_refused_and_shallower_files_still_import() {
        let list = |levels: usize| {
            (0..levels)
                .map(|level| format!("{}- item\n", "  ".repeat(level)))
                .collect::<String>()
        };
        let quote = |levels: usize| format!("{} text\n", ">".repeat(levels));
        let opens = |body: &str| crate::editor::document::Document::parse(body.into()).is_ok();
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        let write = |name: &str, content: &str| {
            let path = directory.path().join(name);
            std::fs::write(&path, content).unwrap();
            path
        };
        let deep = [("list.md", list(31)), ("quote.md", quote(62))].map(|(name, content)| {
            let meeting = data::parse("md", "Deep", &content).unwrap().remove(0);
            assert!(!opens(meeting.documents[0]["body"].as_str().unwrap()));
            (write(name, &content), content)
        });
        let shallow = [
            write("shallow-list.md", &list(30)),
            write("shallow-quote.md", &quote(61)),
        ];
        futures::executor::block_on(async {
            ready.receive().await.unwrap();
            let stored = async || {
                runtime
                    .read_rows(
                        "SELECT s.id, d.body FROM sessions s LEFT JOIN session_documents d ON d.session_id = s.id".into(),
                        vec![],
                    )
                    .unwrap()
                    .receive()
                    .await
                    .unwrap()
            };
            for (path, content) in &deep {
                let error = data::import_files(
                    &runtime,
                    vec![shallow[0].clone(), path.clone()],
                    CancellationToken::new(),
                )
                .await
                .unwrap_err()
                .to_string();
                assert!(error.contains(&data::file_name(path)), "{error}");
                assert!(error.contains("nested too deeply"), "{error}");
                assert!(stored().await.is_empty());
                assert_eq!(&std::fs::read_to_string(path).unwrap(), content);
            }

            let [list, quote] = deep.map(|(path, _)| path);
            let [shallow_list, shallow_quote] = shallow;
            let result = run(
                &runtime,
                "granola",
                read_files(vec![list, shallow_list, quote, shallow_quote]).unwrap(),
                Mode::Export,
            )
            .await
            .unwrap();
            assert_eq!((result.imported, result.errors), (2, 2));
            assert_eq!(result.too_nested, ["list.md", "quote.md"]);
            assert!(result.too_large.is_empty());
            let notes = stored().await;
            assert_eq!(notes.len(), 2);
            assert!(
                notes
                    .iter()
                    .all(|note| opens(note["body"].as_str().unwrap()))
            );
            runtime.shutdown().await.unwrap();
        });
    }
}
